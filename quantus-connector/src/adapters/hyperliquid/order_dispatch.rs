//! Atomic ledger/cancel claim, post-claim evidence & deadline guard, sealed HTTP send, and explicit
//! persistence & exposure reservation tracking.
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Currency, Qty,
};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    adapters::hyperliquid::{
        errors::{HlError, HlErrorKind},
        exposure::HlExposureTracker,
        http::{HlHttpClient, HlTransportError},
        order::{HlExchangeOrderStatus, HlOrderSubmitOutcome},
        order_gate::{seal_authorized_exchange, HlWriteGuard},
        order_reply::classify_order_reply,
        order_wire::HlOrderTypeSpec,
    },
    order::{
        AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerRecord, OrderLedgerPort,
        PayloadFingerprint,
    },
};

pub(crate) enum ClaimSlot {
    Claimed(u64),
    AlreadyClaimed(Box<LedgerRecord>),
}

pub(crate) struct PreparedDispatch {
    pub(crate) cloid: String,
    pub(crate) nonce: u64,
    pub(crate) expires_after: u64,
    pub(crate) earliest_evidence_expiry: UtcInstant,
    pub(crate) body: Value,
}

pub(crate) struct OrderSendCtx<'a> {
    pub(crate) guard: &'a HlWriteGuard<'a>,
    pub(crate) prepared: PreparedDispatch,
    pub(crate) order_type: HlOrderTypeSpec,
    pub(crate) attempt_id: u64,
    pub(crate) requested_qty_dec: Decimal,
    pub(crate) requested_qty: Qty,
    pub(crate) claimed_at: UtcInstant,
    pub(crate) exposure_tracker: &'a HlExposureTracker,
    pub(crate) reservation_token: Option<u64>,
}

pub(crate) async fn claim_hl_intent<L: OrderLedgerPort + ?Sized>(
    guard: &HlWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    cloid: &str,
    requested_qty: &Qty,
    claimed_at: UtcInstant,
    ledger: &L,
) -> Result<ClaimSlot, HlError> {
    let usdc = Currency::new("USDC").map_err(|_| HlError::invalid_order("hl_currency_error"))?;
    let claim = ClaimRequest {
        intent_key: guard.intent_key.clone(),
        fingerprint: fingerprint.clone(),
        client_order_id: cloid.to_owned(),
        requested_qty: requested_qty.clone(),
        order_currency: usdc,
        generation: guard.policy.generation,
        claimed_at,
    };
    map_claim_decision(ledger.claim_sending(&claim).await, cloid)
}

pub(crate) fn map_claim_decision(
    decision: Result<ClaimDecision, crate::order::LedgerError>,
    expected_cloid: &str,
) -> Result<ClaimSlot, HlError> {
    match decision {
        Ok(ClaimDecision::Claimed { attempt_id }) => Ok(ClaimSlot::Claimed(attempt_id)),
        Ok(ClaimDecision::AlreadyClaimed(record)) => {
            if record.client_order_id != expected_cloid {
                return Err(HlError::new(
                    HlErrorKind::IdempotencyConflict,
                    "hl_replay_cloid_mismatch",
                ));
            }
            Ok(ClaimSlot::AlreadyClaimed(record))
        }
        Ok(ClaimDecision::Conflict { .. }) => Err(HlError::new(
            HlErrorKind::IdempotencyConflict,
            "hl_intent_fingerprint_conflict",
        )),
        Ok(ClaimDecision::GenerationMismatch { .. }) => Err(HlError::new(
            HlErrorKind::IdempotencyConflict,
            "hl_policy_generation_mismatch",
        )),
        Err(err) => Err(HlError::new(HlErrorKind::LedgerError, err.reason)),
    }
}

pub(crate) async fn send_and_record_order<L, C>(
    http: &HlHttpClient,
    ctx: OrderSendCtx<'_>,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<HlOrderSubmitOutcome, HlError>
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    if let Some((reason, send_now)) = pre_send_violation(ctx.guard, &ctx.prepared, clock, deadline)
    {
        ctx.exposure_tracker
            .release_token(ctx.guard.intent_key, ctx.reservation_token);
        return persist_order_not_sent(ledger, &ctx, reason, send_now).await;
    }
    let sealed = match seal_authorized_exchange(ctx.prepared.body.clone()) {
        Ok(s) => s,
        Err(err) => {
            ctx.exposure_tracker
                .release_token(ctx.guard.intent_key, ctx.reservation_token);
            let obs = clock.now().unwrap_or(ctx.claimed_at);
            return persist_order_not_sent(ledger, &ctx, err.reason, obs).await;
        }
    };
    let http_res = http.post_authorized_exchange(sealed, deadline).await;
    let observed_at = clock.now().unwrap_or(ctx.claimed_at);
    let (status, outcome) = match http_res {
        Ok(raw) => classify_order_reply(
            &raw,
            ctx.order_type,
            &ctx.prepared.cloid,
            ctx.requested_qty_dec,
            &ctx.requested_qty,
            observed_at,
        ),
        Err(HlTransportError::PreSend { reason }) => {
            ctx.exposure_tracker
                .release_token(ctx.guard.intent_key, ctx.reservation_token);
            return persist_order_not_sent(ledger, &ctx, reason, observed_at).await;
        }
        Err(HlTransportError::Uncertain { reason }) => (
            HlExchangeOrderStatus::PendingReconcile {
                reason: reason.clone(),
            },
            AttemptOutcome::Unknown {
                reason,
                observed_at,
            },
        ),
    };
    persist_order_dispatch_result(ledger, ctx, status, &outcome, observed_at).await
}

async fn persist_order_dispatch_result<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    ctx: OrderSendCtx<'_>,
    status: HlExchangeOrderStatus,
    outcome: &AttemptOutcome,
    observed_at: UtcInstant,
) -> Result<HlOrderSubmitOutcome, HlError> {
    match ledger
        .record_outcome(ctx.guard.intent_key, ctx.attempt_id, outcome)
        .await
    {
        Ok(saved) => {
            update_exposure_after_order_outcome(
                ctx.exposure_tracker,
                ctx.guard.intent_key,
                ctx.reservation_token,
                &status,
                observed_at,
            );
            Ok(HlOrderSubmitOutcome::Dispatched {
                attempt_id: ctx.attempt_id,
                cloid: ctx.prepared.cloid,
                nonce: ctx.prepared.nonce,
                expires_after: ctx.prepared.expires_after,
                status,
                record: Box::new(saved),
            })
        }
        // The reservation stays in flight at full size until reconciliation.
        Err(err) => Ok(HlOrderSubmitOutcome::PersistenceUncertain {
            attempt_id: ctx.attempt_id,
            cloid: ctx.prepared.cloid,
            nonce: ctx.prepared.nonce,
            expires_after: ctx.prepared.expires_after,
            venue_status: status,
            ledger_error: err.reason,
            requires_reconcile: true,
        }),
    }
}

fn update_exposure_after_order_outcome(
    tracker: &HlExposureTracker,
    intent_key: &IntentKey,
    token: Option<u64>,
    status: &HlExchangeOrderStatus,
    observed_at: UtcInstant,
) {
    match status {
        HlExchangeOrderStatus::Rejected { .. } => tracker.release_token(intent_key, token),
        HlExchangeOrderStatus::Resting { .. } => {
            tracker.mark_accepted(intent_key, token, Decimal::ZERO, observed_at);
        }
        HlExchangeOrderStatus::Filled { total_sz, .. } => {
            tracker.mark_accepted(intent_key, token, *total_sz, observed_at);
        }
        // Outcome unknown: the full quantity keeps counting as in flight until reconciliation.
        HlExchangeOrderStatus::PendingReconcile { .. } => {}
    }
}

pub(crate) fn pre_send_violation<C: Clock + ?Sized>(
    guard: &HlWriteGuard<'_>,
    prepared: &PreparedDispatch,
    clock: &C,
    deadline: Deadline,
) -> Option<(String, UtcInstant)> {
    let Ok(send_now) = clock.now() else {
        return Some((
            "hl_clock_failure_before_dispatch".to_owned(),
            guard.policy.expires_at,
        ));
    };
    if deadline.remaining().is_none_or(|rem| rem.is_zero()) {
        return Some((
            "hl_http_deadline_expired_before_dispatch".to_owned(),
            send_now,
        ));
    }
    if send_now.utc() >= guard.policy.expires_at.utc() {
        return Some(("hl_policy_expired_before_dispatch".to_owned(), send_now));
    }
    if send_now.utc() >= prepared.earliest_evidence_expiry.utc() {
        return Some(("hl_evidence_expired_before_dispatch".to_owned(), send_now));
    }
    if guard.approval.approved_at.utc() > send_now.utc() {
        return Some(("hl_approval_in_future_before_dispatch".to_owned(), send_now));
    }
    let Ok(now_ms) = instant_to_ms(send_now) else {
        return Some(("hl_invalid_clock_ms_before_dispatch".to_owned(), send_now));
    };
    if now_ms >= prepared.expires_after {
        return Some(("hl_action_expired_before_dispatch".to_owned(), send_now));
    }
    None
}

async fn persist_order_not_sent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    ctx: &OrderSendCtx<'_>,
    reason: String,
    observed_at: UtcInstant,
) -> Result<HlOrderSubmitOutcome, HlError> {
    let outcome = AttemptOutcome::NotSent {
        reason: reason.clone(),
        observed_at,
    };
    match ledger
        .record_outcome(ctx.guard.intent_key, ctx.attempt_id, &outcome)
        .await
    {
        Ok(saved) => Ok(HlOrderSubmitOutcome::NotSent {
            attempt_id: ctx.attempt_id,
            cloid: ctx.prepared.cloid.clone(),
            reason,
            record: Box::new(saved),
        }),
        Err(err) => Ok(HlOrderSubmitOutcome::PersistenceUncertain {
            attempt_id: ctx.attempt_id,
            cloid: ctx.prepared.cloid.clone(),
            nonce: ctx.prepared.nonce,
            expires_after: ctx.prepared.expires_after,
            venue_status: HlExchangeOrderStatus::PendingReconcile { reason },
            ledger_error: err.reason,
            requires_reconcile: true,
        }),
    }
}

pub(crate) fn instant_to_ms(now: UtcInstant) -> Result<u64, HlError> {
    let nanos = now.utc().unix_timestamp_nanos();
    let millis = nanos / 1_000_000;
    u64::try_from(millis)
        .map_err(|_| HlError::new(HlErrorKind::ClockFailure, "hl_invalid_nonce_ms"))
}
