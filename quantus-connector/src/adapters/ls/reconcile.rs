//! LS order reconciliation and durable attribution against the parent order.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::ls::{
        env::{resolve_us_venue, validate_ls_read_scope, validate_read_origin},
        http::LsTransport,
        read_orders::{
            collect_kr_order_rows, collect_us_order_rows, fetch_raw_kr_order_pages,
            fetch_raw_us_order_pages, resolve_explicit_us_ord_dt,
        },
        reconcile_cancel::attribute_cancel,
        reconcile_eval::{
            evaluate_kr_reconcile_rows, evaluate_us_reconcile_rows, EvaluatedLsReconcile,
        },
        reconcile_snapshot::{build_ls_reconcile_snapshot, LsSnapshotCtx},
        reconcile_target::{verify_reconcile_target, VerifiedReconcileTarget},
        types::LsReconcileTarget,
    },
    core::{ConnectorError, Market, Scope},
    CancelLedgerPort, ReconcileSnapshot,
};

pub(crate) async fn reconcile_order<L, C>(
    transport: &LsTransport,
    scope: &Scope,
    target: &LsReconcileTarget,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
where
    L: CancelLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    validate_read_origin(transport.env, &transport.origin, false)?;
    validate_ls_read_scope(scope, transport.allow_overseas)?;
    let verified = match verify_reconcile_target(transport, scope, target, ledger).await? {
        Observed::Known(v) => v,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let (evaluated, pages_fetched, observed_at) =
        match fetch_and_evaluate(transport, scope, target, &verified, clock, deadline).await? {
            Observed::Known(tuple) => tuple,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
    let ctx = LsSnapshotCtx {
        account_ref: &scope.account_ref,
        market: scope.market,
        expected_symbol: &verified.norm_symbol,
        record: &verified.parent,
        pages_fetched,
        observed_at,
    };
    let snapshot = match build_ls_reconcile_snapshot(&ctx, &evaluated) {
        Observed::Known(snap) => snap,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    if let Err(err) = ledger
        .save_reconcile(&verified.parent.intent_key, &snapshot)
        .await
    {
        return Ok(Observed::Unknown {
            reason: format!("ls_reconcile_ledger_save_failed:{}", err.reason),
        });
    }
    if let Some(cancel) = &verified.cancel {
        if let Err(reason) = attribute_cancel(ledger, cancel, &snapshot, &evaluated).await {
            return Ok(Observed::Unknown { reason });
        }
    }
    Ok(Observed::Known(snapshot))
}

async fn fetch_and_evaluate<C: Clock + ?Sized>(
    transport: &LsTransport,
    scope: &Scope,
    target: &LsReconcileTarget,
    verified: &VerifiedReconcileTarget,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<(EvaluatedLsReconcile, usize, qb_types::time::UtcInstant)>, ConnectorError> {
    match scope.market {
        Market::Kr => {
            let (pages, pages_fetched, observed_at) =
                match fetch_raw_kr_order_pages(transport, None, clock, deadline).await {
                    Observed::Known(tuple) => tuple,
                    Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
                };
            let raw_rows = match collect_kr_order_rows(&pages) {
                Ok(rows) => rows,
                Err(reason) => return Ok(Observed::Unknown { reason }),
            };
            match evaluate_kr_reconcile_rows(
                &verified.query_order_id,
                &verified.norm_symbol,
                &raw_rows,
            ) {
                Ok(eval) => Ok(Observed::Known((eval, pages_fetched, observed_at))),
                Err(reason) => Ok(Observed::Unknown { reason }),
            }
        }
        Market::Us => {
            let venue = resolve_us_venue(transport.us_venue, target.us_venue)?;
            let ord_dt = resolve_explicit_us_ord_dt(transport, target.ord_dt.as_deref())?;
            let (pages, pages_fetched, observed_at) =
                match fetch_raw_us_order_pages(transport, venue, &ord_dt, None, clock, deadline)
                    .await
                {
                    Observed::Known(tuple) => tuple,
                    Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
                };
            let raw_rows = match collect_us_order_rows(&pages) {
                Ok(rows) => rows,
                Err(reason) => return Ok(Observed::Unknown { reason }),
            };
            match evaluate_us_reconcile_rows(
                &verified.bound_account,
                venue,
                &verified.query_order_id,
                &verified.norm_symbol,
                verified.parent.intent_key.side,
                &raw_rows,
            ) {
                Ok(eval) => Ok(Observed::Known((eval, pages_fetched, observed_at))),
                Err(reason) => Ok(Observed::Unknown { reason }),
            }
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}
