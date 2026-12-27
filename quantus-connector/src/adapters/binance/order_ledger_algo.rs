//! Post-dispatch outcome mapping and `record_outcome` persistence for Binance Linear algo exits.
use qb_types::{
    time::{Clock, UtcInstant},
    Qty,
};

use crate::{
    adapters::binance::{
        order_ledger::BinanceDispatchRecordCtx,
        order_ledger_finish::{
            clock_fail_pair, not_sent_pair, persist_or_unknown, resolve_dispatch_clock,
        },
        order_outcomes::{
            BinanceAlgoDispatchOutcome, BinanceAlgoSubmitOutcome, BinanceCancelAlgoOutcome,
            BinanceCancelAlgoSubmitOutcome, BinanceOrderError,
        },
    },
    order::{AttemptOutcome, OrderLedgerPort},
};

pub(crate) async fn finish_algo_dispatch<L, C>(
    ledger: &L,
    ctx: BinanceDispatchRecordCtx<'_>,
    dispatch: Result<BinanceAlgoDispatchOutcome, BinanceOrderError>,
    clock: &C,
) -> BinanceAlgoSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let (observed_at, clock_ok) = resolve_dispatch_clock(clock, ctx.claimed_at);
    let (outcome, attempt) = map_algo_dispatch(clock_ok, dispatch, ctx.requested_qty, observed_at);
    let (outcome, record) = persist_or_unknown(ledger, &ctx, &attempt, outcome, |reason| {
        BinanceAlgoDispatchOutcome::Unknown { reason }
    })
    .await;
    BinanceAlgoSubmitOutcome::Dispatched {
        attempt_id: ctx.attempt_id,
        client_algo_id: ctx.client_order_id,
        outcome,
        record,
    }
}

pub(crate) async fn finish_cancel_algo_dispatch<L, C>(
    ledger: &L,
    ctx: BinanceDispatchRecordCtx<'_>,
    dispatch: Result<BinanceCancelAlgoOutcome, BinanceOrderError>,
    clock: &C,
) -> BinanceCancelAlgoSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let (observed_at, clock_ok) = resolve_dispatch_clock(clock, ctx.claimed_at);
    let (outcome, attempt) = map_cancel_algo_dispatch(clock_ok, dispatch, observed_at);
    let (outcome, record) = persist_or_unknown(ledger, &ctx, &attempt, outcome, |reason| {
        BinanceCancelAlgoOutcome::Unknown { reason }
    })
    .await;
    BinanceCancelAlgoSubmitOutcome::Dispatched {
        attempt_id: ctx.attempt_id,
        client_order_id: ctx.client_order_id,
        outcome,
        record,
    }
}

fn map_algo_dispatch(
    clock_ok: bool,
    dispatch: Result<BinanceAlgoDispatchOutcome, BinanceOrderError>,
    requested_qty: &Qty,
    observed_at: UtcInstant,
) -> (BinanceAlgoDispatchOutcome, AttemptOutcome) {
    if !clock_ok {
        return clock_fail_pair(observed_at, |reason| BinanceAlgoDispatchOutcome::Unknown {
            reason,
        });
    }
    match dispatch {
        Ok(BinanceAlgoDispatchOutcome::Accepted {
            algo_id,
            client_algo_id,
            parent_client_order_id,
            algo_status,
        }) => (
            BinanceAlgoDispatchOutcome::Accepted {
                algo_id: algo_id.clone(),
                client_algo_id,
                parent_client_order_id,
                algo_status,
            },
            AttemptOutcome::Accepted {
                vendor_id: algo_id,
                accepted_qty: requested_qty.clone(),
                observed_at,
            },
        ),
        Ok(BinanceAlgoDispatchOutcome::Rejected {
            code,
            error_kind,
            reason,
        }) => (
            BinanceAlgoDispatchOutcome::Rejected {
                code,
                error_kind,
                reason: reason.clone(),
            },
            AttemptOutcome::Rejected {
                reason,
                observed_at,
            },
        ),
        Ok(BinanceAlgoDispatchOutcome::Unknown { reason }) => (
            BinanceAlgoDispatchOutcome::Unknown {
                reason: reason.clone(),
            },
            AttemptOutcome::Unknown {
                reason,
                observed_at,
            },
        ),
        Err(err) => not_sent_pair(err, observed_at, |reason| {
            BinanceAlgoDispatchOutcome::Unknown { reason }
        }),
    }
}

fn map_cancel_algo_dispatch(
    clock_ok: bool,
    dispatch: Result<BinanceCancelAlgoOutcome, BinanceOrderError>,
    observed_at: UtcInstant,
) -> (BinanceCancelAlgoOutcome, AttemptOutcome) {
    if !clock_ok {
        return clock_fail_pair(observed_at, |reason| BinanceCancelAlgoOutcome::Unknown {
            reason,
        });
    }
    match dispatch {
        Ok(BinanceCancelAlgoOutcome::CancelPendingReconcile {
            algo_id,
            client_algo_id,
        }) => {
            let reason = format!("binance_algo_cancel_pending_reconcile:{algo_id}");
            (
                BinanceCancelAlgoOutcome::CancelPendingReconcile {
                    algo_id,
                    client_algo_id,
                },
                AttemptOutcome::Unknown {
                    reason,
                    observed_at,
                },
            )
        }
        Ok(BinanceCancelAlgoOutcome::Rejected {
            code,
            error_kind,
            reason,
        }) => (
            BinanceCancelAlgoOutcome::Rejected {
                code,
                error_kind,
                reason: reason.clone(),
            },
            AttemptOutcome::Rejected {
                reason,
                observed_at,
            },
        ),
        Ok(BinanceCancelAlgoOutcome::Unknown { reason }) => (
            BinanceCancelAlgoOutcome::Unknown {
                reason: reason.clone(),
            },
            AttemptOutcome::Unknown {
                reason,
                observed_at,
            },
        ),
        Err(err) => not_sent_pair(err, observed_at, |reason| {
            BinanceCancelAlgoOutcome::Unknown { reason }
        }),
    }
}
