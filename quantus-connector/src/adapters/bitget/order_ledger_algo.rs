//! Post-dispatch ledger persistence helpers for Bitget linear TP/SL protection writes.
use qb_types::{
    time::{Clock, UtcInstant},
    Qty,
};

use crate::{
    adapters::bitget::{
        order::{
            BitgetAlgoDispatchOutcome, BitgetAlgoSubmitOutcome, BitgetCancelAlgoOutcome,
            BitgetCancelAlgoSubmitOutcome, BitgetOrderError,
        },
        order_ledger::BitgetDispatchRecordCtx,
        order_ledger_finish::resolve_clock,
    },
    order::{AttemptOutcome, OrderLedgerPort},
};

pub(crate) async fn finish_algo_dispatch<L, C>(
    ledger: &L,
    ctx: BitgetDispatchRecordCtx<'_>,
    outcome_in: Result<BitgetAlgoDispatchOutcome, BitgetOrderError>,
    clock: &C,
) -> BitgetAlgoSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let (observed_at, clock_ok) = resolve_clock(clock, ctx.claimed_at);
    let (mut outcome, attempt) =
        map_algo_attempt(clock_ok, outcome_in, ctx.requested_qty, observed_at);
    let record = match ledger
        .record_outcome(ctx.intent_key, ctx.attempt_id, &attempt)
        .await
    {
        Ok(rec) => Some(Box::new(rec)),
        Err(err) => {
            outcome = BitgetAlgoDispatchOutcome::Unknown {
                reason: format!("bitget_ledger_record_outcome_failed:{}", err.reason),
                rate_limit: None,
            };
            None
        }
    };
    BitgetAlgoSubmitOutcome::Dispatched {
        attempt_id: ctx.attempt_id,
        client_order_id: ctx.client_order_id,
        outcome,
        record,
    }
}

fn map_algo_attempt(
    clock_ok: bool,
    outcome_in: Result<BitgetAlgoDispatchOutcome, BitgetOrderError>,
    requested_qty: &Qty,
    observed_at: UtcInstant,
) -> (BitgetAlgoDispatchOutcome, AttemptOutcome) {
    if !clock_ok {
        let reason = "post_dispatch_clock_failure".to_owned();
        return (
            BitgetAlgoDispatchOutcome::Unknown {
                reason: reason.clone(),
                rate_limit: None,
            },
            AttemptOutcome::Unknown {
                reason,
                observed_at,
            },
        );
    }
    match outcome_in {
        Ok(BitgetAlgoDispatchOutcome::Accepted {
            algo_id,
            client_oid,
            plan_type,
        }) => (
            BitgetAlgoDispatchOutcome::Accepted {
                algo_id: algo_id.clone(),
                client_oid,
                plan_type,
            },
            AttemptOutcome::Accepted {
                vendor_id: algo_id,
                accepted_qty: requested_qty.clone(),
                observed_at,
            },
        ),
        Ok(BitgetAlgoDispatchOutcome::Rejected {
            code,
            msg,
            error_kind,
        }) => {
            let reason = format!("bitget_code_{code}_{}", error_kind.as_code_str());
            (
                BitgetAlgoDispatchOutcome::Rejected {
                    code,
                    msg,
                    error_kind,
                },
                AttemptOutcome::Rejected {
                    reason,
                    observed_at,
                },
            )
        }
        Ok(BitgetAlgoDispatchOutcome::Unknown { reason, rate_limit }) => (
            BitgetAlgoDispatchOutcome::Unknown {
                reason: reason.clone(),
                rate_limit,
            },
            AttemptOutcome::Unknown {
                reason,
                observed_at,
            },
        ),
        Err(err) => {
            let reason = format!("post_claim_not_sent:{err}");
            (
                BitgetAlgoDispatchOutcome::Unknown {
                    reason: reason.clone(),
                    rate_limit: None,
                },
                AttemptOutcome::NotSent {
                    reason,
                    observed_at,
                },
            )
        }
    }
}

pub(crate) async fn finish_cancel_algo_dispatch<L, C>(
    ledger: &L,
    ctx: BitgetDispatchRecordCtx<'_>,
    outcome_in: Result<BitgetCancelAlgoOutcome, BitgetOrderError>,
    clock: &C,
) -> BitgetCancelAlgoSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let (observed_at, clock_ok) = resolve_clock(clock, ctx.claimed_at);
    let (mut outcome, attempt) = map_cancel_algo_attempt(clock_ok, outcome_in, observed_at);
    let record = match ledger
        .record_outcome(ctx.intent_key, ctx.attempt_id, &attempt)
        .await
    {
        Ok(rec) => Some(Box::new(rec)),
        Err(err) => {
            outcome = BitgetCancelAlgoOutcome::Unknown {
                reason: format!("bitget_ledger_record_outcome_failed:{}", err.reason),
                rate_limit: None,
            };
            None
        }
    };
    BitgetCancelAlgoSubmitOutcome::Dispatched {
        attempt_id: ctx.attempt_id,
        client_order_id: ctx.client_order_id,
        outcome,
        record,
    }
}

fn map_cancel_algo_attempt(
    clock_ok: bool,
    outcome_in: Result<BitgetCancelAlgoOutcome, BitgetOrderError>,
    observed_at: UtcInstant,
) -> (BitgetCancelAlgoOutcome, AttemptOutcome) {
    if !clock_ok {
        let reason = "post_dispatch_clock_failure".to_owned();
        return (
            BitgetCancelAlgoOutcome::Unknown {
                reason: reason.clone(),
                rate_limit: None,
            },
            AttemptOutcome::Unknown {
                reason,
                observed_at,
            },
        );
    }
    match outcome_in {
        Ok(BitgetCancelAlgoOutcome::CancelPendingReconcile { algo_id }) => (
            BitgetCancelAlgoOutcome::CancelPendingReconcile {
                algo_id: algo_id.clone(),
            },
            AttemptOutcome::Unknown {
                reason: format!("bitget_cancel_algo_pending_reconcile:{algo_id}"),
                observed_at,
            },
        ),
        Ok(BitgetCancelAlgoOutcome::Rejected {
            code,
            msg,
            error_kind,
        }) => {
            let reason = format!("bitget_code_{code}_{}", error_kind.as_code_str());
            (
                BitgetCancelAlgoOutcome::Rejected {
                    code,
                    msg,
                    error_kind,
                },
                AttemptOutcome::Rejected {
                    reason,
                    observed_at,
                },
            )
        }
        Ok(BitgetCancelAlgoOutcome::Unknown { reason, rate_limit }) => (
            BitgetCancelAlgoOutcome::Unknown {
                reason: reason.clone(),
                rate_limit,
            },
            AttemptOutcome::Unknown {
                reason,
                observed_at,
            },
        ),
        Err(err) => {
            let reason = format!("post_claim_not_sent:{err}");
            (
                BitgetCancelAlgoOutcome::Unknown {
                    reason: reason.clone(),
                    rate_limit: None,
                },
                AttemptOutcome::NotSent {
                    reason,
                    observed_at,
                },
            )
        }
    }
}
