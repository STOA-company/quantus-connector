//! Read-only DBFI paginated order reconciliation verifying exact conservation before ledger save.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::dbfi::{
        env::validate_dbfi_read_scope,
        http::DbfiTransport,
        read_history::{collect_history_row_maps, fetch_raw_history_pages},
        read_parse::{normalize_input_symbol, parse_positive_order_no_str, utc_yyyymmdd},
        reconcile_eval::evaluate_reconcile_rows,
        reconcile_snapshot::{build_dbfi_reconcile_snapshot, DbfiSnapshotCtx},
        types::{DbfiExecutionFilter, DbfiHistoryQuery, DbfiReconcileTarget},
    },
    core::{ConnectorError, Market, Scope},
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
};

/// Reconciles one DBFI KR or US order across all `cont_yn`-complete transaction-history pages,
/// verifies conservation and monotonicity, and persists into `ledger`.
pub(crate) async fn reconcile_order<L, C>(
    transport: &DbfiTransport,
    scope: &Scope,
    target: &DbfiReconcileTarget,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    validate_dbfi_read_scope(scope, transport.allow_overseas)?;
    target
        .intent_key
        .validate()
        .map_err(|_| ConnectorError::invalid_config("invalid_dbfi_reconcile_intent_key"))?;
    let target_order_no = parse_positive_order_no_str(&target.order_id)
        .ok_or_else(|| ConnectorError::invalid_config("dbfi_invalid_order_no"))?;
    let norm_symbol = normalize_input_symbol(scope.market, &target.symbol)
        .ok_or_else(|| ConnectorError::unsupported("dbfi_invalid_symbol"))?;
    if target.intent_key.account_id != scope.account_ref {
        return Ok(Observed::Unknown {
            reason: "dbfi_reconcile_account_mismatch".to_owned(),
        });
    }
    let Some(intent_sym) = normalize_input_symbol(scope.market, &target.intent_key.instrument_id)
    else {
        return Ok(Observed::Unknown {
            reason: "dbfi_reconcile_invalid_intent_symbol".to_owned(),
        });
    };
    if intent_sym != norm_symbol {
        return Ok(Observed::Unknown {
            reason: "dbfi_reconcile_symbol_mismatch".to_owned(),
        });
    }
    let record = match ledger.load_record(&target.intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return Ok(Observed::Unknown {
                reason: "dbfi_reconcile_intent_not_in_ledger".to_owned(),
            });
        }
        Err(err) => {
            return Ok(Observed::Unknown {
                reason: format!("dbfi_reconcile_ledger_load_failed:{}", err.reason),
            });
        }
    };
    let query = build_reconcile_history_query(scope.market, target, &norm_symbol, clock)?;
    let (pages, pages_fetched, observed_at) =
        match fetch_raw_history_pages(transport, scope.market, &query, clock, deadline).await? {
            Observed::Known(tuple) => tuple,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
    let raw_rows = match collect_history_row_maps(scope.market, &pages) {
        Ok(rows) => rows,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let evaluated = match evaluate_reconcile_rows(
        scope.market,
        &scope.account_ref,
        target_order_no,
        &norm_symbol,
        &raw_rows,
    ) {
        Ok(eval) => eval,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let ctx = DbfiSnapshotCtx {
        account_ref: &scope.account_ref,
        market: scope.market,
        expected_symbol: &norm_symbol,
        record: &record,
        pages_fetched,
        observed_at,
    };
    let snapshot = match build_dbfi_reconcile_snapshot(&ctx, &evaluated) {
        Observed::Known(snap) => snap,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    if let Err(err) = ledger.save_reconcile(&target.intent_key, &snapshot).await {
        return Ok(Observed::Unknown {
            reason: format!("dbfi_reconcile_ledger_save_failed:{}", err.reason),
        });
    }
    Ok(Observed::Known(snapshot))
}

fn build_reconcile_history_query<C: Clock + ?Sized>(
    market: Market,
    target: &DbfiReconcileTarget,
    norm_symbol: &str,
    clock: &C,
) -> Result<DbfiHistoryQuery, ConnectorError> {
    match market {
        Market::Kr => Ok(DbfiHistoryQuery {
            start_date: None,
            end_date: None,
            symbol: None,
            side: None,
            execution_status: DbfiExecutionFilter::All,
        }),
        Market::Us => {
            let today = utc_yyyymmdd(clock.now().map_err(|_| ConnectorError::ClockFailure)?);
            Ok(DbfiHistoryQuery {
                start_date: Some(target.start_date.clone().unwrap_or_else(|| today.clone())),
                end_date: Some(target.end_date.clone().unwrap_or(today)),
                symbol: Some(norm_symbol.to_owned()),
                side: None,
                execution_status: DbfiExecutionFilter::All,
            })
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}
