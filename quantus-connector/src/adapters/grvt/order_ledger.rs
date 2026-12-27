//! Atomic ledger claim and fail-closed post-dispatch outcome persistence for GRVT writes.
use qb_types::{
    time::{Clock, UtcInstant},
    Currency, Qty,
};

use crate::{
    adapters::grvt::{
        order::{
            GrvtCancelOutcome, GrvtCancelSubmitOutcome, GrvtOrderDispatchOutcome, GrvtOrderError,
            GrvtOrderSubmitOutcome,
        },
        order_gate::GrvtWriteGuard,
    },
    order::{
        AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerRecord, OrderLedgerPort,
        PayloadFingerprint,
    },
    order_gate::PayloadConflict,
};

pub(crate) enum GrvtClaimSlot {
    Acquired(u64),
    Existing(Box<LedgerRecord>),
}

pub(crate) struct GrvtRecordCtx<'a> {
    pub(crate) intent_key: &'a IntentKey,
    pub(crate) attempt_id: u64,
    pub(crate) client_order_id: String,
    pub(crate) requested_qty: &'a Qty,
    pub(crate) claimed_at: UtcInstant,
}

pub(crate) async fn claim_grvt_intent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    guard: &GrvtWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    client_order_id: &str,
    requested_qty: &Qty,
    claimed_at: UtcInstant,
) -> Result<GrvtClaimSlot, GrvtOrderError> {
    let usdt = Currency::new("USDT")
        .map_err(|_| GrvtOrderError::pre_send_rejected("grvt_currency_error"))?;
    let claim = ClaimRequest {
        intent_key: guard.intent_key.clone(),
        fingerprint: fingerprint.clone(),
        client_order_id: client_order_id.to_owned(),
        requested_qty: requested_qty.clone(),
        order_currency: usdt,
        generation: guard.policy.generation,
        claimed_at,
    };
    match ledger.claim_sending(&claim).await {
        Ok(ClaimDecision::Claimed { attempt_id }) => Ok(GrvtClaimSlot::Acquired(attempt_id)),
        Ok(ClaimDecision::AlreadyClaimed(record)) => Ok(GrvtClaimSlot::Existing(record)),
        Ok(ClaimDecision::Conflict {
            existing_fingerprint,
        }) => Err(GrvtOrderError::Conflict(Box::new(PayloadConflict {
            intent_key: guard.intent_key.clone(),
            existing_fingerprint,
            requested_fingerprint: fingerprint.clone(),
        }))),
        Ok(ClaimDecision::GenerationMismatch { expected, actual }) => {
            Err(GrvtOrderError::policy_rejected(format!(
                "ledger_generation_mismatch_expected_{expected}_actual_{actual}"
            )))
        }
        Err(err) => Err(GrvtOrderError::LedgerUnavailable { reason: err.reason }),
    }
}

pub(crate) async fn finish_grvt_order_dispatch<L, C>(
    ledger: &L,
    ctx: GrvtRecordCtx<'_>,
    outcome: GrvtOrderDispatchOutcome,
    was_not_sent: Option<String>,
    clock: &C,
) -> GrvtOrderSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let observed_at = clock.now().unwrap_or(ctx.claimed_at);
    let attempt = match was_not_sent {
        Some(reason) => AttemptOutcome::NotSent {
            reason,
            observed_at,
        },
        None => map_order_outcome_to_attempt(&outcome, ctx.requested_qty, observed_at),
    };
    match ledger
        .record_outcome(ctx.intent_key, ctx.attempt_id, &attempt)
        .await
    {
        Ok(saved) => GrvtOrderSubmitOutcome::Dispatched {
            attempt_id: ctx.attempt_id,
            client_order_id: ctx.client_order_id,
            outcome,
            record: Some(Box::new(saved)),
        },
        Err(err) => GrvtOrderSubmitOutcome::Dispatched {
            attempt_id: ctx.attempt_id,
            client_order_id: ctx.client_order_id,
            outcome: GrvtOrderDispatchOutcome::Unknown {
                reason: format!("grvt_ledger_record_outcome_failed:{}", err.reason),
            },
            record: None,
        },
    }
}

pub(crate) async fn finish_grvt_cancel_dispatch<L, C>(
    ledger: &L,
    ctx: GrvtRecordCtx<'_>,
    outcome: GrvtCancelOutcome,
    clock: &C,
) -> GrvtCancelSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let observed_at = clock.now().unwrap_or(ctx.claimed_at);
    let attempt = match &outcome {
        GrvtCancelOutcome::CancelPendingReconcile { reason, .. } => AttemptOutcome::Unknown {
            reason: reason.clone(),
            observed_at,
        },
        GrvtCancelOutcome::Rejected { kind, code } => AttemptOutcome::Rejected {
            reason: match code {
                Some(c) => format!("grvt_{}_code_{c}", kind.as_tag()),
                None => format!("grvt_{}", kind.as_tag()),
            },
            observed_at,
        },
        GrvtCancelOutcome::Unknown { reason } => AttemptOutcome::Unknown {
            reason: reason.clone(),
            observed_at,
        },
    };
    match ledger
        .record_outcome(ctx.intent_key, ctx.attempt_id, &attempt)
        .await
    {
        Ok(saved) => GrvtCancelSubmitOutcome::Dispatched {
            attempt_id: ctx.attempt_id,
            client_order_id: ctx.client_order_id,
            outcome,
            record: Some(Box::new(saved)),
        },
        Err(err) => GrvtCancelSubmitOutcome::Dispatched {
            attempt_id: ctx.attempt_id,
            client_order_id: ctx.client_order_id,
            outcome: GrvtCancelOutcome::Unknown {
                reason: format!("grvt_ledger_record_outcome_failed:{}", err.reason),
            },
            record: None,
        },
    }
}

fn map_order_outcome_to_attempt(
    outcome: &GrvtOrderDispatchOutcome,
    requested_qty: &Qty,
    observed_at: UtcInstant,
) -> AttemptOutcome {
    match outcome {
        GrvtOrderDispatchOutcome::Accepted { order_id, .. } => AttemptOutcome::Accepted {
            vendor_id: order_id.clone(),
            accepted_qty: requested_qty.clone(),
            observed_at,
        },
        GrvtOrderDispatchOutcome::Pending {
            order_id: Some(oid),
            ..
        } => AttemptOutcome::Accepted {
            vendor_id: oid.clone(),
            accepted_qty: requested_qty.clone(),
            observed_at,
        },
        GrvtOrderDispatchOutcome::Pending { order_id: None, .. } => AttemptOutcome::Unknown {
            reason: "grvt_order_pending_unconfirmed_id".to_owned(),
            observed_at,
        },
        GrvtOrderDispatchOutcome::Rejected {
            kind,
            code,
            reject_reason,
        } => {
            let reason = match (code, reject_reason) {
                (Some(c), _) => format!("grvt_{}_code_{c}", kind.as_tag()),
                (None, Some(r)) => format!("grvt_{}_{}", kind.as_tag(), r.as_str()),
                (None, None) => format!("grvt_{}", kind.as_tag()),
            };
            AttemptOutcome::Rejected {
                reason,
                observed_at,
            }
        }
        GrvtOrderDispatchOutcome::Unknown { reason } => AttemptOutcome::Unknown {
            reason: reason.clone(),
            observed_at,
        },
    }
}
