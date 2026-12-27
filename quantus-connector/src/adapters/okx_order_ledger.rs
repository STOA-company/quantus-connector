//! Atomic ledger claim and post-dispatch outcome recording for OKX order and cancel writes.
use qb_types::{
    time::{Clock, UtcInstant},
    Qty,
};

use crate::{
    adapters::{
        okx_order::{
            OkxCancelOutcome, OkxCancelSubmitOutcome, OkxOrderDispatchOutcome, OkxOrderError,
            OkxOrderRowOutcome, OkxOrderSubmitOutcome,
        },
        okx_order_fingerprint::NotionalSummary,
        okx_order_gate::OkxWriteGuard,
    },
    order::{
        AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerRecord, OrderLedgerPort,
        PayloadFingerprint,
    },
    order_gate::PayloadConflict,
};

pub(crate) enum OkxClaimSlot {
    Acquired(u64),
    Existing(Box<LedgerRecord>),
}

pub(crate) struct DispatchRecordCtx<'a> {
    pub(crate) intent_key: &'a IntentKey,
    pub(crate) attempt_id: u64,
    pub(crate) client_order_id: String,
    pub(crate) requested_qty: &'a Qty,
    pub(crate) claimed_at: UtcInstant,
}

pub(crate) async fn claim_okx_intent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    guard: &OkxWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    client_order_id: &str,
    notional: &NotionalSummary,
    claimed_at: UtcInstant,
) -> Result<OkxClaimSlot, OkxOrderError> {
    let claim = ClaimRequest {
        intent_key: guard.intent_key.clone(),
        fingerprint: fingerprint.clone(),
        client_order_id: client_order_id.to_owned(),
        requested_qty: notional.requested_qty.clone(),
        order_currency: notional.currency.clone(),
        generation: guard.policy.generation,
        claimed_at,
    };
    match ledger.claim_sending(&claim).await {
        Ok(ClaimDecision::Claimed { attempt_id }) => Ok(OkxClaimSlot::Acquired(attempt_id)),
        Ok(ClaimDecision::AlreadyClaimed(record)) => Ok(OkxClaimSlot::Existing(record)),
        Ok(ClaimDecision::Conflict {
            existing_fingerprint,
        }) => Err(OkxOrderError::Conflict(Box::new(PayloadConflict {
            intent_key: guard.intent_key.clone(),
            existing_fingerprint,
            requested_fingerprint: fingerprint.clone(),
        }))),
        Ok(ClaimDecision::GenerationMismatch { expected, actual }) => {
            Err(OkxOrderError::policy_rejected(format!(
                "ledger_generation_mismatch_expected_{expected}_actual_{actual}"
            )))
        }
        Err(error) => Err(OkxOrderError::LedgerUnavailable {
            reason: error.reason,
        }),
    }
}

pub(crate) async fn finish_okx_order_dispatch<L, C>(
    ledger: &L,
    ctx: DispatchRecordCtx<'_>,
    dispatch: Result<OkxOrderDispatchOutcome, OkxOrderError>,
    clock: &C,
) -> OkxOrderSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let observed_at = clock.now().unwrap_or(ctx.claimed_at);
    let (outcome, attempt_outcome) = match dispatch {
        Ok(outcome) => {
            let attempt = map_order_dispatch_to_attempt(&outcome, ctx.requested_qty, observed_at);
            (outcome, attempt)
        }
        Err(err) => {
            let reason = format!("post_claim_not_sent:{err}");
            (
                OkxOrderDispatchOutcome::Unknown {
                    reason: reason.clone(),
                },
                AttemptOutcome::NotSent {
                    reason,
                    observed_at,
                },
            )
        }
    };
    let record = ledger
        .record_outcome(ctx.intent_key, ctx.attempt_id, &attempt_outcome)
        .await
        .ok()
        .map(Box::new);
    OkxOrderSubmitOutcome::Dispatched {
        attempt_id: ctx.attempt_id,
        client_order_id: ctx.client_order_id,
        outcome,
        record,
    }
}

pub(crate) async fn finish_okx_cancel_dispatch<L, C>(
    ledger: &L,
    ctx: DispatchRecordCtx<'_>,
    dispatch: Result<OkxCancelOutcome, OkxOrderError>,
    clock: &C,
) -> OkxCancelSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let observed_at = clock.now().unwrap_or(ctx.claimed_at);
    let (outcome, attempt_outcome) = match dispatch {
        Ok(outcome) => {
            let attempt = map_cancel_to_attempt(&outcome, ctx.requested_qty, observed_at);
            (outcome, attempt)
        }
        Err(err) => {
            let reason = format!("post_claim_not_sent:{err}");
            (
                OkxCancelOutcome::Unknown {
                    reason: reason.clone(),
                },
                AttemptOutcome::NotSent {
                    reason,
                    observed_at,
                },
            )
        }
    };
    let record = ledger
        .record_outcome(ctx.intent_key, ctx.attempt_id, &attempt_outcome)
        .await
        .ok()
        .map(Box::new);
    OkxCancelSubmitOutcome::Dispatched {
        attempt_id: ctx.attempt_id,
        client_order_id: ctx.client_order_id,
        outcome,
        record,
    }
}

fn map_order_dispatch_to_attempt(
    outcome: &OkxOrderDispatchOutcome,
    requested_qty: &Qty,
    observed_at: UtcInstant,
) -> AttemptOutcome {
    match outcome {
        OkxOrderDispatchOutcome::Single(row) => map_row_to_attempt(row, requested_qty, observed_at),
        OkxOrderDispatchOutcome::Batch(rows) => {
            if !rows.is_empty()
                && rows
                    .iter()
                    .all(|r| matches!(r, OkxOrderRowOutcome::Accepted { .. }))
            {
                let vendor_id = rows
                    .iter()
                    .filter_map(|r| match r {
                        OkxOrderRowOutcome::Accepted { ord_id, .. } => Some(ord_id.as_str()),
                        OkxOrderRowOutcome::Rejected { .. }
                        | OkxOrderRowOutcome::Unknown { .. } => None,
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                AttemptOutcome::Accepted {
                    vendor_id,
                    accepted_qty: requested_qty.clone(),
                    observed_at,
                }
            } else if !rows.is_empty()
                && rows
                    .iter()
                    .all(|r| matches!(r, OkxOrderRowOutcome::Rejected { .. }))
            {
                AttemptOutcome::Rejected {
                    reason: "okx_batch_all_rejected".to_owned(),
                    observed_at,
                }
            } else {
                AttemptOutcome::Unknown {
                    reason: "okx_batch_partial_or_unknown".to_owned(),
                    observed_at,
                }
            }
        }
        OkxOrderDispatchOutcome::Unknown { reason } => AttemptOutcome::Unknown {
            reason: reason.clone(),
            observed_at,
        },
    }
}

fn map_row_to_attempt(
    row: &OkxOrderRowOutcome,
    requested_qty: &Qty,
    observed_at: UtcInstant,
) -> AttemptOutcome {
    match row {
        OkxOrderRowOutcome::Accepted { ord_id, .. } => AttemptOutcome::Accepted {
            vendor_id: ord_id.clone(),
            accepted_qty: requested_qty.clone(),
            observed_at,
        },
        OkxOrderRowOutcome::Rejected { s_code, s_msg } => AttemptOutcome::Rejected {
            reason: format_rejection(s_code, s_msg),
            observed_at,
        },
        OkxOrderRowOutcome::Unknown { reason } => AttemptOutcome::Unknown {
            reason: reason.clone(),
            observed_at,
        },
    }
}

fn map_cancel_to_attempt(
    outcome: &OkxCancelOutcome,
    requested_qty: &Qty,
    observed_at: UtcInstant,
) -> AttemptOutcome {
    match outcome {
        OkxCancelOutcome::CancelAck { ord_id, cl_ord_id } => AttemptOutcome::Accepted {
            vendor_id: ord_id
                .clone()
                .or_else(|| cl_ord_id.clone())
                .unwrap_or_else(|| "okx_cancel_ack".to_owned()),
            accepted_qty: requested_qty.clone(),
            observed_at,
        },
        OkxCancelOutcome::Rejected { s_code, s_msg } => AttemptOutcome::Rejected {
            reason: format_rejection(s_code, s_msg),
            observed_at,
        },
        OkxCancelOutcome::Unknown { reason } => AttemptOutcome::Unknown {
            reason: reason.clone(),
            observed_at,
        },
    }
}

fn format_rejection(s_code: &str, s_msg: &str) -> String {
    if s_msg.is_empty() {
        format!("okx_s_code_{s_code}")
    } else {
        format!("okx_s_code_{s_code}:{s_msg}")
    }
}
