//! Post-dispatch outcome mapping and durable `record_outcome` persistence for Binance order/cancel writes.
use qb_types::{
    time::{Clock, UtcInstant},
    Qty,
};

use crate::{
    adapters::binance::{
        order_ledger::BinanceDispatchRecordCtx,
        order_outcomes::{
            BinanceCancelOutcome, BinanceCancelSubmitOutcome, BinanceOrderDispatchOutcome,
            BinanceOrderError, BinanceOrderSubmitOutcome,
        },
    },
    order::{AttemptOutcome, LedgerRecord, OrderLedgerPort},
};

pub(crate) async fn finish_order_dispatch<L, C>(
    ledger: &L,
    ctx: BinanceDispatchRecordCtx<'_>,
    dispatch: Result<BinanceOrderDispatchOutcome, BinanceOrderError>,
    clock: &C,
) -> BinanceOrderSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let (observed_at, clock_ok) = resolve_dispatch_clock(clock, ctx.claimed_at);
    let (outcome, attempt) = map_order_dispatch(clock_ok, dispatch, ctx.requested_qty, observed_at);
    let (outcome, record) = persist_or_unknown(ledger, &ctx, &attempt, outcome, |reason| {
        BinanceOrderDispatchOutcome::Unknown { reason }
    })
    .await;
    BinanceOrderSubmitOutcome::Dispatched {
        attempt_id: ctx.attempt_id,
        client_order_id: ctx.client_order_id,
        outcome,
        record,
    }
}

pub(crate) async fn finish_cancel_dispatch<L, C>(
    ledger: &L,
    ctx: BinanceDispatchRecordCtx<'_>,
    dispatch: Result<BinanceCancelOutcome, BinanceOrderError>,
    clock: &C,
) -> BinanceCancelSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let (observed_at, clock_ok) = resolve_dispatch_clock(clock, ctx.claimed_at);
    let (outcome, attempt) = map_cancel_dispatch(clock_ok, dispatch, observed_at);
    let (outcome, record) = persist_or_unknown(ledger, &ctx, &attempt, outcome, |reason| {
        BinanceCancelOutcome::Unknown { reason }
    })
    .await;
    BinanceCancelSubmitOutcome::Dispatched {
        attempt_id: ctx.attempt_id,
        client_order_id: ctx.client_order_id,
        outcome,
        record,
    }
}

pub(crate) async fn persist_or_unknown<L, T, F>(
    ledger: &L,
    ctx: &BinanceDispatchRecordCtx<'_>,
    attempt: &AttemptOutcome,
    outcome: T,
    make_unknown: F,
) -> (T, Option<Box<LedgerRecord>>)
where
    L: OrderLedgerPort + ?Sized,
    F: FnOnce(String) -> T,
{
    match ledger
        .record_outcome(ctx.intent_key, ctx.attempt_id, attempt)
        .await
    {
        Ok(rec) => (outcome, Some(Box::new(rec))),
        Err(err) => (
            make_unknown(format!(
                "binance_ledger_record_outcome_failed:{}",
                err.reason
            )),
            None,
        ),
    }
}

pub(crate) fn resolve_dispatch_clock<C: Clock + ?Sized>(
    clock: &C,
    claimed_at: UtcInstant,
) -> (UtcInstant, bool) {
    match clock.now() {
        Ok(ts) => (ts, true),
        Err(_) => (claimed_at, false),
    }
}

pub(crate) fn clock_fail_pair<T, F>(observed_at: UtcInstant, make_unknown: F) -> (T, AttemptOutcome)
where
    F: FnOnce(String) -> T,
{
    let reason = "post_dispatch_clock_failure".to_owned();
    (
        make_unknown(reason.clone()),
        AttemptOutcome::Unknown {
            reason,
            observed_at,
        },
    )
}

pub(crate) fn not_sent_pair<T, F>(
    err: BinanceOrderError,
    observed_at: UtcInstant,
    make_unknown: F,
) -> (T, AttemptOutcome)
where
    F: FnOnce(String) -> T,
{
    let reason = format!("post_claim_not_sent:{err}");
    (
        make_unknown(reason.clone()),
        AttemptOutcome::NotSent {
            reason,
            observed_at,
        },
    )
}

fn map_order_dispatch(
    clock_ok: bool,
    dispatch: Result<BinanceOrderDispatchOutcome, BinanceOrderError>,
    requested_qty: &Qty,
    observed_at: UtcInstant,
) -> (BinanceOrderDispatchOutcome, AttemptOutcome) {
    if !clock_ok {
        return clock_fail_pair(observed_at, |reason| BinanceOrderDispatchOutcome::Unknown {
            reason,
        });
    }
    match dispatch {
        Ok(BinanceOrderDispatchOutcome::Accepted {
            order_id,
            client_order_id,
        }) => (
            BinanceOrderDispatchOutcome::Accepted {
                order_id: order_id.clone(),
                client_order_id,
            },
            AttemptOutcome::Accepted {
                vendor_id: order_id,
                accepted_qty: requested_qty.clone(),
                observed_at,
            },
        ),
        Ok(BinanceOrderDispatchOutcome::Rejected {
            code,
            error_kind,
            reason,
        }) => (
            BinanceOrderDispatchOutcome::Rejected {
                code,
                error_kind,
                reason: reason.clone(),
            },
            AttemptOutcome::Rejected {
                reason,
                observed_at,
            },
        ),
        Ok(BinanceOrderDispatchOutcome::Unknown { reason }) => (
            BinanceOrderDispatchOutcome::Unknown {
                reason: reason.clone(),
            },
            AttemptOutcome::Unknown {
                reason,
                observed_at,
            },
        ),
        Err(err) => not_sent_pair(err, observed_at, |reason| {
            BinanceOrderDispatchOutcome::Unknown { reason }
        }),
    }
}

fn map_cancel_dispatch(
    clock_ok: bool,
    dispatch: Result<BinanceCancelOutcome, BinanceOrderError>,
    observed_at: UtcInstant,
) -> (BinanceCancelOutcome, AttemptOutcome) {
    if !clock_ok {
        return clock_fail_pair(observed_at, |reason| BinanceCancelOutcome::Unknown {
            reason,
        });
    }
    match dispatch {
        Ok(BinanceCancelOutcome::CancelPendingReconcile {
            order_id,
            client_order_id,
        }) => {
            let reason = format!("binance_cancel_pending_reconcile:{order_id}");
            (
                BinanceCancelOutcome::CancelPendingReconcile {
                    order_id,
                    client_order_id,
                },
                AttemptOutcome::Unknown {
                    reason,
                    observed_at,
                },
            )
        }
        Ok(BinanceCancelOutcome::Rejected {
            code,
            error_kind,
            reason,
        }) => (
            BinanceCancelOutcome::Rejected {
                code,
                error_kind,
                reason: reason.clone(),
            },
            AttemptOutcome::Rejected {
                reason,
                observed_at,
            },
        ),
        Ok(BinanceCancelOutcome::Unknown { reason }) => (
            BinanceCancelOutcome::Unknown {
                reason: reason.clone(),
            },
            AttemptOutcome::Unknown {
                reason,
                observed_at,
            },
        ),
        Err(err) => not_sent_pair(err, observed_at, |reason| BinanceCancelOutcome::Unknown {
            reason,
        }),
    }
}
