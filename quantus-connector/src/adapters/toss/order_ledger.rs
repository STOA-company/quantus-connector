//! Atomic ledger claim, cancel pre-binding checks, and outcome recording for Toss writes.
use qb_types::{
    time::{Clock, UtcInstant},
    Qty,
};

use crate::{
    adapters::toss::{
        order::{
            TossCancelOrderRequest, TossCancelOutcome, TossCancelSubmitOutcome,
            TossOrderDispatchOutcome, TossOrderError, TossOrderSubmitOutcome,
        },
        order_fingerprint::TossNotionalSummary,
        order_gate::TossWriteGuard,
    },
    core::Scope,
    order::{
        AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerRecord, LedgerState,
        OrderLedgerPort, PayloadFingerprint,
    },
    order_gate::PayloadConflict,
    reconcile::ReconcileStatus,
};

pub(crate) enum TossClaimSlot {
    Acquired(u64),
    Existing(Box<LedgerRecord>),
}

pub(crate) struct TossDispatchRecordCtx<'a> {
    pub(crate) intent_key: &'a IntentKey,
    pub(crate) attempt_id: u64,
    pub(crate) client_order_id: String,
    pub(crate) requested_qty: &'a Qty,
    pub(crate) claimed_at: UtcInstant,
}

pub(crate) async fn verify_original_order_in_ledger<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    request: &TossCancelOrderRequest,
) -> Result<(), TossOrderError> {
    let orig = match ledger.load_record(&request.original_intent_key).await {
        Ok(Some(record)) => record,
        Ok(None) => {
            return Err(TossOrderError::pre_send_rejected(
                "toss_cancel_original_order_not_in_ledger",
            ));
        }
        Err(err) => return Err(TossOrderError::LedgerUnavailable { reason: err.reason }),
    };
    if orig.intent_key.account_id != scope.account_ref {
        return Err(TossOrderError::pre_send_rejected(
            "toss_cancel_account_mismatch",
        ));
    }
    if orig.intent_key.instrument_id != request.symbol {
        return Err(TossOrderError::pre_send_rejected(
            "toss_cancel_symbol_mismatch",
        ));
    }
    if orig
        .reconciled
        .as_ref()
        .is_some_and(|snap| snap.status == ReconcileStatus::Closed)
    {
        return Err(TossOrderError::pre_send_rejected(
            "toss_cancel_order_already_closed",
        ));
    }
    let known_vendor_id = orig
        .reconciled
        .as_ref()
        .map(|snap| snap.vendor_id.as_str())
        .or(match &orig.state {
            LedgerState::Accepted { vendor_id, .. } => Some(vendor_id.as_str()),
            LedgerState::Sending
            | LedgerState::NotSent { .. }
            | LedgerState::Rejected { .. }
            | LedgerState::Unknown { .. } => None,
        });
    let Some(vendor_id) = known_vendor_id else {
        return Err(TossOrderError::pre_send_rejected(
            "toss_cancel_original_order_unconfirmed",
        ));
    };
    if vendor_id != request.order_id {
        return Err(TossOrderError::pre_send_rejected(
            "toss_cancel_order_id_mismatch",
        ));
    }
    Ok(())
}

pub(crate) async fn claim_toss_intent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    guard: &TossWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    client_order_id: &str,
    notional: &TossNotionalSummary,
    claimed_at: UtcInstant,
) -> Result<TossClaimSlot, TossOrderError> {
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
        Ok(ClaimDecision::Claimed { attempt_id }) => Ok(TossClaimSlot::Acquired(attempt_id)),
        Ok(ClaimDecision::AlreadyClaimed(record)) => Ok(TossClaimSlot::Existing(record)),
        Ok(ClaimDecision::Conflict {
            existing_fingerprint,
        }) => Err(TossOrderError::Conflict(Box::new(PayloadConflict {
            intent_key: guard.intent_key.clone(),
            existing_fingerprint,
            requested_fingerprint: fingerprint.clone(),
        }))),
        Ok(ClaimDecision::GenerationMismatch { expected, actual }) => {
            Err(TossOrderError::policy_rejected(format!(
                "ledger_generation_mismatch_expected_{expected}_actual_{actual}"
            )))
        }
        Err(err) => Err(TossOrderError::LedgerUnavailable { reason: err.reason }),
    }
}

pub(crate) async fn finish_toss_order_dispatch<L, C>(
    ledger: &L,
    ctx: TossDispatchRecordCtx<'_>,
    dispatch: Result<TossOrderDispatchOutcome, TossOrderError>,
    clock: &C,
) -> TossOrderSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let (observed_at, clock_ok) = match clock.now() {
        Ok(ts) => (ts, true),
        Err(_) => (ctx.claimed_at, false),
    };
    let (outcome, attempt) = map_order_dispatch(clock_ok, dispatch, ctx.requested_qty, observed_at);
    let (outcome, record) = match ledger
        .record_outcome(ctx.intent_key, ctx.attempt_id, &attempt)
        .await
    {
        Ok(rec) => (outcome, Some(Box::new(rec))),
        Err(err) => (
            TossOrderDispatchOutcome::Unknown {
                reason: format!("toss_ledger_record_outcome_failed:{}", err.reason),
            },
            None,
        ),
    };
    TossOrderSubmitOutcome::Dispatched {
        attempt_id: ctx.attempt_id,
        client_order_id: ctx.client_order_id,
        outcome,
        record,
    }
}

pub(crate) async fn finish_toss_cancel_dispatch<L, C>(
    ledger: &L,
    ctx: TossDispatchRecordCtx<'_>,
    dispatch: Result<TossCancelOutcome, TossOrderError>,
    clock: &C,
) -> TossCancelSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let (observed_at, clock_ok) = match clock.now() {
        Ok(ts) => (ts, true),
        Err(_) => (ctx.claimed_at, false),
    };
    let (outcome, attempt) = map_cancel_dispatch(clock_ok, dispatch, observed_at);
    let (outcome, record) = match ledger
        .record_outcome(ctx.intent_key, ctx.attempt_id, &attempt)
        .await
    {
        Ok(rec) => (outcome, Some(Box::new(rec))),
        Err(err) => (
            TossCancelOutcome::Unknown {
                reason: format!("toss_ledger_record_outcome_failed:{}", err.reason),
            },
            None,
        ),
    };
    TossCancelSubmitOutcome::Dispatched {
        attempt_id: ctx.attempt_id,
        client_order_id: ctx.client_order_id,
        outcome,
        record,
    }
}

fn format_rejected_reason(status_code: u16, code: Option<&str>) -> String {
    match code {
        Some(clean) => format!("toss_rejected_{status_code}_{clean}"),
        None => format!("toss_rejected_{status_code}"),
    }
}

fn map_order_dispatch(
    clock_ok: bool,
    dispatch: Result<TossOrderDispatchOutcome, TossOrderError>,
    requested_qty: &Qty,
    observed_at: UtcInstant,
) -> (TossOrderDispatchOutcome, AttemptOutcome) {
    if !clock_ok {
        return order_unknown("post_dispatch_clock_failure".to_owned(), observed_at);
    }
    match dispatch {
        Ok(TossOrderDispatchOutcome::Accepted {
            order_id,
            client_order_id,
        }) => (
            TossOrderDispatchOutcome::Accepted {
                order_id: order_id.clone(),
                client_order_id,
            },
            AttemptOutcome::Accepted {
                vendor_id: order_id,
                accepted_qty: requested_qty.clone(),
                observed_at,
            },
        ),
        Ok(TossOrderDispatchOutcome::Rejected { status_code, code }) => {
            let reason = format_rejected_reason(status_code, code.as_deref());
            (
                TossOrderDispatchOutcome::Rejected { status_code, code },
                AttemptOutcome::Rejected {
                    reason,
                    observed_at,
                },
            )
        }
        Ok(TossOrderDispatchOutcome::Unknown { reason }) => order_unknown(reason, observed_at),
        Err(err) => {
            let reason = format!("post_claim_not_sent:{err}");
            (
                TossOrderDispatchOutcome::Unknown {
                    reason: reason.clone(),
                },
                AttemptOutcome::NotSent {
                    reason,
                    observed_at,
                },
            )
        }
    }
}

fn map_cancel_dispatch(
    clock_ok: bool,
    dispatch: Result<TossCancelOutcome, TossOrderError>,
    observed_at: UtcInstant,
) -> (TossCancelOutcome, AttemptOutcome) {
    if !clock_ok {
        return cancel_unknown("post_dispatch_clock_failure".to_owned(), observed_at);
    }
    match dispatch {
        Ok(TossCancelOutcome::CancelPendingReconcile {
            order_id,
            ack_order_id,
            ack_status,
        }) => {
            let reason = format!("toss_cancel_pending_reconcile:{order_id}");
            (
                TossCancelOutcome::CancelPendingReconcile {
                    order_id,
                    ack_order_id,
                    ack_status,
                },
                AttemptOutcome::Unknown {
                    reason,
                    observed_at,
                },
            )
        }
        Ok(TossCancelOutcome::Rejected { status_code, code }) => {
            let reason = format_rejected_reason(status_code, code.as_deref());
            (
                TossCancelOutcome::Rejected { status_code, code },
                AttemptOutcome::Rejected {
                    reason,
                    observed_at,
                },
            )
        }
        Ok(TossCancelOutcome::Unknown { reason }) => cancel_unknown(reason, observed_at),
        Err(err) => {
            let reason = format!("post_claim_not_sent:{err}");
            (
                TossCancelOutcome::Unknown {
                    reason: reason.clone(),
                },
                AttemptOutcome::NotSent {
                    reason,
                    observed_at,
                },
            )
        }
    }
}

fn order_unknown(
    reason: String,
    observed_at: UtcInstant,
) -> (TossOrderDispatchOutcome, AttemptOutcome) {
    (
        TossOrderDispatchOutcome::Unknown {
            reason: reason.clone(),
        },
        AttemptOutcome::Unknown {
            reason,
            observed_at,
        },
    )
}

fn cancel_unknown(reason: String, observed_at: UtcInstant) -> (TossCancelOutcome, AttemptOutcome) {
    (
        TossCancelOutcome::Unknown {
            reason: reason.clone(),
        },
        AttemptOutcome::Unknown {
            reason,
            observed_at,
        },
    )
}
