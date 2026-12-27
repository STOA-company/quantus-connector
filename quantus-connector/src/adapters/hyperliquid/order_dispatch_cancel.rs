//! Cancel-link claim, post-claim expiry guard, sealed HTTP send, and `mark_cancel_sent` persistence.
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Currency, Qty,
};

use crate::{
    adapters::hyperliquid::{
        errors::HlError,
        http::{HlHttpClient, HlTransportError},
        order::HlCancelSubmitOutcome,
        order_dispatch::{map_claim_decision, pre_send_violation, ClaimSlot, PreparedDispatch},
        order_gate::{seal_authorized_exchange, HlWriteGuard},
        order_reply::{classify_cancel_reply, CancelReplyClass},
    },
    cancel_ledger::{
        CancelAttributionMode, CancelClaimRequest, CancelLedgerPort, MarkCancelSentRequest,
        DEFAULT_CANCEL_LEASE_SECS,
    },
    order::{AttemptOutcome, ClaimRequest, IntentKey, OrderLedgerPort, PayloadFingerprint},
};

pub(crate) struct CancelSendCtx<'a> {
    pub(crate) guard: &'a HlWriteGuard<'a>,
    pub(crate) prepared: PreparedDispatch,
    pub(crate) attempt_id: u64,
    pub(crate) vendor_tag: String,
    pub(crate) cancel_qty: Qty,
    pub(crate) claimed_at: UtcInstant,
}

pub(crate) async fn claim_hl_cancel_intent<L: CancelLedgerPort + ?Sized>(
    guard: &HlWriteGuard<'_>,
    parent_key: &IntentKey,
    fingerprint: &PayloadFingerprint,
    cancel_cloid: &str,
    cancel_qty: &Qty,
    claimed_at: UtcInstant,
    ledger: &L,
) -> Result<ClaimSlot, HlError> {
    let usdc = Currency::new("USDC").map_err(|_| HlError::invalid_order("hl_currency_error"))?;
    let req = CancelClaimRequest {
        claim: ClaimRequest {
            intent_key: guard.intent_key.clone(),
            fingerprint: fingerprint.clone(),
            client_order_id: cancel_cloid.to_owned(),
            requested_qty: cancel_qty.clone(),
            order_currency: usdc,
            generation: guard.policy.generation,
            claimed_at,
        },
        parent_key: parent_key.clone(),
        attribution_mode: CancelAttributionMode::Cumulative,
        lease_secs: Some(DEFAULT_CANCEL_LEASE_SECS),
    };
    // Re-checks under the ledger lock that the approved quantity still is the full remainder.
    map_claim_decision(
        ledger.claim_full_remaining_cancel_sending(&req).await,
        cancel_cloid,
    )
}

pub(crate) async fn send_and_record_cancel<L, C>(
    http: &HlHttpClient,
    ctx: CancelSendCtx<'_>,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<HlCancelSubmitOutcome, HlError>
where
    L: CancelLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    if let Some((reason, send_now)) = pre_send_violation(ctx.guard, &ctx.prepared, clock, deadline)
    {
        return persist_cancel_not_sent(ledger, &ctx, reason, send_now).await;
    }
    let sealed = match seal_authorized_exchange(ctx.prepared.body.clone()) {
        Ok(s) => s,
        Err(err) => {
            let obs = clock.now().unwrap_or(ctx.claimed_at);
            return persist_cancel_not_sent(ledger, &ctx, err.reason, obs).await;
        }
    };
    let http_res = http.post_authorized_exchange(sealed, deadline).await;
    let observed_at = clock.now().unwrap_or(ctx.claimed_at);
    let reply_class = match http_res {
        Ok(raw) => classify_cancel_reply(&raw),
        Err(HlTransportError::PreSend { reason }) => {
            return persist_cancel_not_sent(ledger, &ctx, reason, observed_at).await;
        }
        Err(HlTransportError::Uncertain { reason }) => CancelReplyClass::PendingReconcile(reason),
    };
    persist_cancel_reply(ledger, ctx, reply_class, observed_at).await
}

async fn persist_cancel_reply<L: CancelLedgerPort + ?Sized>(
    ledger: &L,
    ctx: CancelSendCtx<'_>,
    reply_class: CancelReplyClass,
    observed_at: UtcInstant,
) -> Result<HlCancelSubmitOutcome, HlError> {
    match reply_class {
        CancelReplyClass::Accepted => {
            let mark = MarkCancelSentRequest {
                attempt_id: ctx.attempt_id,
                vendor_id: ctx.vendor_tag.clone(),
                accepted_qty: ctx.cancel_qty.clone(),
                observed_at,
            };
            if let Err(err) = ledger.mark_cancel_sent(ctx.guard.intent_key, &mark).await {
                return Ok(cancel_uncertain(&ctx, "accepted".to_owned(), err.reason));
            }
            match ledger.load_record(ctx.guard.intent_key).await {
                Ok(Some(saved)) => Ok(HlCancelSubmitOutcome::Accepted {
                    attempt_id: ctx.attempt_id,
                    nonce: ctx.prepared.nonce,
                    expires_after: ctx.prepared.expires_after,
                    record: Box::new(saved),
                }),
                Ok(None) => Ok(cancel_uncertain(
                    &ctx,
                    "accepted".to_owned(),
                    "hl_cancel_record_missing_after_mark_sent".to_owned(),
                )),
                Err(err) => Ok(cancel_uncertain(&ctx, "accepted".to_owned(), err.reason)),
            }
        }
        CancelReplyClass::Rejected(reason) => {
            let attempt = AttemptOutcome::Rejected {
                reason: reason.clone(),
                observed_at,
            };
            match ledger
                .record_outcome(ctx.guard.intent_key, ctx.attempt_id, &attempt)
                .await
            {
                Ok(saved) => Ok(HlCancelSubmitOutcome::Rejected {
                    attempt_id: ctx.attempt_id,
                    nonce: ctx.prepared.nonce,
                    expires_after: ctx.prepared.expires_after,
                    reason,
                    record: Box::new(saved),
                }),
                Err(err) => Ok(cancel_uncertain(&ctx, reason, err.reason)),
            }
        }
        CancelReplyClass::PendingReconcile(reason) => {
            let attempt = AttemptOutcome::Unknown {
                reason: reason.clone(),
                observed_at,
            };
            match ledger
                .record_outcome(ctx.guard.intent_key, ctx.attempt_id, &attempt)
                .await
            {
                Ok(saved) => Ok(HlCancelSubmitOutcome::PendingReconcile {
                    attempt_id: ctx.attempt_id,
                    nonce: ctx.prepared.nonce,
                    expires_after: ctx.prepared.expires_after,
                    reason,
                    record: Box::new(saved),
                }),
                Err(err) => Ok(cancel_uncertain(&ctx, reason, err.reason)),
            }
        }
    }
}

fn cancel_uncertain(
    ctx: &CancelSendCtx<'_>,
    detail: String,
    ledger_error: String,
) -> HlCancelSubmitOutcome {
    HlCancelSubmitOutcome::PersistenceUncertain {
        attempt_id: ctx.attempt_id,
        nonce: ctx.prepared.nonce,
        expires_after: ctx.prepared.expires_after,
        detail,
        ledger_error,
        requires_reconcile: true,
    }
}

async fn persist_cancel_not_sent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    ctx: &CancelSendCtx<'_>,
    reason: String,
    observed_at: UtcInstant,
) -> Result<HlCancelSubmitOutcome, HlError> {
    let outcome = AttemptOutcome::NotSent {
        reason: reason.clone(),
        observed_at,
    };
    match ledger
        .record_outcome(ctx.guard.intent_key, ctx.attempt_id, &outcome)
        .await
    {
        Ok(saved) => Ok(HlCancelSubmitOutcome::NotSent {
            attempt_id: ctx.attempt_id,
            reason,
            record: Box::new(saved),
        }),
        Err(err) => Ok(cancel_uncertain(ctx, reason, err.reason)),
    }
}
