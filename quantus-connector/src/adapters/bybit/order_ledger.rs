//! Atomic ledger claim, cancel pre-binding check, and outcome recording for Bybit V5 writes.
use qb_types::{
    time::{Clock, UtcInstant},
    Qty,
};

use crate::{
    adapters::bybit::{
        order::{
            BybitCancelOrderRequest, BybitCancelOutcome, BybitCancelSubmitOutcome,
            BybitOrderDispatchOutcome, BybitOrderError, BybitOrderSubmitOutcome,
        },
        order_fingerprint::BybitNotionalSummary,
        order_gate::BybitWriteGuard,
    },
    core::Scope,
    order::{
        AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerRecord, LedgerState,
        OrderLedgerPort, PayloadFingerprint,
    },
    order_gate::PayloadConflict,
    reconcile::ReconcileStatus,
};

pub(crate) enum BybitClaimSlot {
    Acquired(u64),
    Existing(Box<LedgerRecord>),
}

pub(crate) struct BybitDispatchRecordCtx<'a> {
    pub(crate) intent_key: &'a IntentKey,
    pub(crate) attempt_id: u64,
    pub(crate) client_order_id: String,
    pub(crate) requested_qty: &'a Qty,
    pub(crate) claimed_at: UtcInstant,
}

pub(crate) async fn verify_original_order_in_ledger<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    request: &BybitCancelOrderRequest,
    canonical_symbol: &str,
) -> Result<(), BybitOrderError> {
    let orig = match ledger.load_record(&request.original_intent_key).await {
        Ok(Some(record)) => record,
        Ok(None) => {
            return Err(BybitOrderError::pre_send_rejected(
                "bybit_cancel_original_order_not_in_ledger",
            ));
        }
        Err(err) => {
            return Err(BybitOrderError::LedgerUnavailable { reason: err.reason });
        }
    };
    if orig.intent_key.account_id != scope.account_ref {
        return Err(BybitOrderError::pre_send_rejected(
            "bybit_cancel_account_mismatch",
        ));
    }
    if orig.intent_key.instrument_id != canonical_symbol {
        return Err(BybitOrderError::pre_send_rejected(
            "bybit_cancel_symbol_mismatch",
        ));
    }
    if orig
        .reconciled
        .as_ref()
        .is_some_and(|snap| snap.status == ReconcileStatus::Closed)
    {
        return Err(BybitOrderError::pre_send_rejected(
            "bybit_cancel_order_already_closed",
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
        return Err(BybitOrderError::pre_send_rejected(
            "bybit_cancel_original_order_unconfirmed",
        ));
    };
    if vendor_id != request.order_id {
        return Err(BybitOrderError::pre_send_rejected(
            "bybit_cancel_order_id_mismatch",
        ));
    }
    if request
        .order_link_id
        .as_deref()
        .is_some_and(|link_id| link_id != orig.client_order_id)
    {
        return Err(BybitOrderError::pre_send_rejected(
            "bybit_cancel_order_link_id_mismatch",
        ));
    }
    Ok(())
}

pub(crate) async fn claim_bybit_intent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    guard: &BybitWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    client_order_id: &str,
    notional: &BybitNotionalSummary,
    claimed_at: UtcInstant,
) -> Result<BybitClaimSlot, BybitOrderError> {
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
        Ok(ClaimDecision::Claimed { attempt_id }) => Ok(BybitClaimSlot::Acquired(attempt_id)),
        Ok(ClaimDecision::AlreadyClaimed(record)) => Ok(BybitClaimSlot::Existing(record)),
        Ok(ClaimDecision::Conflict {
            existing_fingerprint,
        }) => Err(BybitOrderError::Conflict(Box::new(PayloadConflict {
            intent_key: guard.intent_key.clone(),
            existing_fingerprint,
            requested_fingerprint: fingerprint.clone(),
        }))),
        Ok(ClaimDecision::GenerationMismatch { expected, actual }) => {
            Err(BybitOrderError::policy_rejected(format!(
                "ledger_generation_mismatch_expected_{expected}_actual_{actual}"
            )))
        }
        Err(err) => Err(BybitOrderError::LedgerUnavailable { reason: err.reason }),
    }
}

fn resolve_dispatch_clock<C: Clock + ?Sized>(
    clock: &C,
    claimed_at: UtcInstant,
) -> (UtcInstant, bool) {
    match clock.now() {
        Ok(ts) => (ts, true),
        Err(_) => (claimed_at, false),
    }
}

pub(crate) async fn finish_order_dispatch<L, C>(
    ledger: &L,
    ctx: BybitDispatchRecordCtx<'_>,
    dispatch: Result<BybitOrderDispatchOutcome, BybitOrderError>,
    clock: &C,
) -> BybitOrderSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let (observed_at, clock_ok) = resolve_dispatch_clock(clock, ctx.claimed_at);
    let (outcome, attempt) = map_order_dispatch(clock_ok, dispatch, ctx.requested_qty, observed_at);
    let (outcome, record) = match ledger
        .record_outcome(ctx.intent_key, ctx.attempt_id, &attempt)
        .await
    {
        Ok(rec) => (outcome, Some(Box::new(rec))),
        Err(err) => (
            BybitOrderDispatchOutcome::Unknown {
                reason: format!("bybit_ledger_record_outcome_failed:{}", err.reason),
            },
            None,
        ),
    };
    BybitOrderSubmitOutcome::Dispatched {
        attempt_id: ctx.attempt_id,
        client_order_id: ctx.client_order_id,
        outcome,
        record,
    }
}

pub(crate) async fn finish_cancel_dispatch<L, C>(
    ledger: &L,
    ctx: BybitDispatchRecordCtx<'_>,
    dispatch: Result<BybitCancelOutcome, BybitOrderError>,
    clock: &C,
) -> BybitCancelSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let (observed_at, clock_ok) = resolve_dispatch_clock(clock, ctx.claimed_at);
    let (outcome, attempt) = map_cancel_dispatch(clock_ok, dispatch, observed_at);
    let (outcome, record) = match ledger
        .record_outcome(ctx.intent_key, ctx.attempt_id, &attempt)
        .await
    {
        Ok(rec) => (outcome, Some(Box::new(rec))),
        Err(err) => (
            BybitCancelOutcome::Unknown {
                reason: format!("bybit_ledger_record_outcome_failed:{}", err.reason),
            },
            None,
        ),
    };
    BybitCancelSubmitOutcome::Dispatched {
        attempt_id: ctx.attempt_id,
        client_order_id: ctx.client_order_id,
        outcome,
        record,
    }
}

fn map_order_dispatch(
    clock_ok: bool,
    dispatch: Result<BybitOrderDispatchOutcome, BybitOrderError>,
    requested_qty: &Qty,
    observed_at: UtcInstant,
) -> (BybitOrderDispatchOutcome, AttemptOutcome) {
    if !clock_ok {
        return unknown_order_pair("post_dispatch_clock_failure".to_owned(), observed_at);
    }
    match dispatch {
        Ok(BybitOrderDispatchOutcome::Accepted {
            order_id,
            order_link_id,
        }) => (
            BybitOrderDispatchOutcome::Accepted {
                order_id: order_id.clone(),
                order_link_id,
            },
            AttemptOutcome::Accepted {
                vendor_id: order_id,
                accepted_qty: requested_qty.clone(),
                observed_at,
            },
        ),
        Ok(BybitOrderDispatchOutcome::Rejected {
            ret_code,
            ret_msg,
            error_kind,
        }) => {
            let reason = format!("bybit_ret_{ret_code}_{}", error_kind.as_code_str());
            (
                BybitOrderDispatchOutcome::Rejected {
                    ret_code,
                    ret_msg,
                    error_kind,
                },
                AttemptOutcome::Rejected {
                    reason,
                    observed_at,
                },
            )
        }
        Ok(BybitOrderDispatchOutcome::Unknown { reason }) => {
            unknown_order_pair(reason, observed_at)
        }
        Err(err) => {
            let reason = format!("post_claim_not_sent:{err}");
            (
                BybitOrderDispatchOutcome::Unknown {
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

fn unknown_order_pair(
    reason: String,
    observed_at: UtcInstant,
) -> (BybitOrderDispatchOutcome, AttemptOutcome) {
    (
        BybitOrderDispatchOutcome::Unknown {
            reason: reason.clone(),
        },
        AttemptOutcome::Unknown {
            reason,
            observed_at,
        },
    )
}

fn map_cancel_dispatch(
    clock_ok: bool,
    dispatch: Result<BybitCancelOutcome, BybitOrderError>,
    observed_at: UtcInstant,
) -> (BybitCancelOutcome, AttemptOutcome) {
    if !clock_ok {
        return unknown_cancel_pair("post_dispatch_clock_failure".to_owned(), observed_at);
    }
    match dispatch {
        Ok(BybitCancelOutcome::CancelPendingReconcile {
            order_id,
            order_link_id,
        }) => {
            let reason = format!("bybit_cancel_pending_reconcile:{order_id}");
            (
                BybitCancelOutcome::CancelPendingReconcile {
                    order_id,
                    order_link_id,
                },
                AttemptOutcome::Unknown {
                    reason,
                    observed_at,
                },
            )
        }
        Ok(BybitCancelOutcome::Rejected {
            ret_code,
            ret_msg,
            error_kind,
        }) => {
            let reason = format!("bybit_ret_{ret_code}_{}", error_kind.as_code_str());
            (
                BybitCancelOutcome::Rejected {
                    ret_code,
                    ret_msg,
                    error_kind,
                },
                AttemptOutcome::Rejected {
                    reason,
                    observed_at,
                },
            )
        }
        Ok(BybitCancelOutcome::Unknown { reason }) => unknown_cancel_pair(reason, observed_at),
        Err(err) => {
            let reason = format!("post_claim_not_sent:{err}");
            (
                BybitCancelOutcome::Unknown {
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

fn unknown_cancel_pair(
    reason: String,
    observed_at: UtcInstant,
) -> (BybitCancelOutcome, AttemptOutcome) {
    (
        BybitCancelOutcome::Unknown {
            reason: reason.clone(),
        },
        AttemptOutcome::Unknown {
            reason,
            observed_at,
        },
    )
}
