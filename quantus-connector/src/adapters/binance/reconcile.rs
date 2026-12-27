//! Read-only Binance Spot/Linear order reconciliation across order status + myTrades/userTrades.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::binance::{
        env::validate_binance_read_scope,
        http::BinanceTransport,
        read::product_path,
        read_orders::{fetch_binance_order_status, LINEAR_USER_TRADES_PATH, SPOT_MY_TRADES_PATH},
        read_trade_parse::parse_my_trades_array,
        read_types::{BinanceOrderLookup, BinanceReconcileTarget, BinanceTradeFill},
        reconcile_eval::evaluate_binance_reconcile,
        types::{binance_is_valid_client_id, parse_binance_symbol, ParsedBinanceSymbol},
    },
    core::{is_safe_identifier, ConnectorError, Scope},
    order::{IntentKey, LedgerRecord, OrderLedgerPort},
    page::{collect_pages, Page},
    reconcile::ReconcileSnapshot,
};

const BINANCE_TRADES_PAGE_LIMIT: usize = 1_000;

struct TradePageQuery<'a> {
    scope: &'a Scope,
    path: &'static str,
    parsed: &'a ParsedBinanceSymbol,
    order_id: &'a str,
}

pub(crate) async fn reconcile_binance_order<L, C>(
    transport: &BinanceTransport,
    scope: &Scope,
    target: &BinanceReconcileTarget,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    validate_binance_read_scope(scope)?;
    let parsed = validate_reconcile_target(scope, target)?;
    if let Err(reason) = verify_target_scope(scope, target, &parsed) {
        return Ok(Observed::Unknown { reason });
    }
    let record = match load_ledger_record(
        ledger,
        &target.intent_key,
        &scope.account_ref,
        &parsed.canonical,
    )
    .await
    {
        Ok(rec) => rec,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let lookup = match build_reconcile_lookup(target, &parsed, &record) {
        Ok(lkp) => lkp,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let order = match fetch_binance_order_status(transport, scope, &lookup, clock, deadline).await?
    {
        Observed::Known(snap) => snap,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let trades_path = product_path(scope.product, SPOT_MY_TRADES_PATH, LINEAR_USER_TRADES_PATH)?;
    let query = TradePageQuery {
        scope,
        path: trades_path,
        parsed: &parsed,
        order_id: &order.order_id,
    };
    let fills_pages = match collect_pages(transport.max_pages, |cursor| {
        fetch_trades_page(transport, &query, cursor, clock, deadline)
    })
    .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let total_pages = fills_pages.pages_fetched.saturating_add(1);
    let snapshot = match evaluate_binance_reconcile(
        &scope.account_ref,
        scope.product,
        &record,
        &order,
        &fills_pages.items,
        total_pages,
        fills_pages.last_observed_at,
    ) {
        Observed::Known(snap) => snap,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    if let Err(err) = ledger.save_reconcile(&target.intent_key, &snapshot).await {
        return Ok(Observed::Unknown {
            reason: format!("binance_reconcile_ledger_save_failed:{}", err.reason),
        });
    }
    Ok(Observed::Known(snapshot))
}

fn validate_reconcile_target(
    scope: &Scope,
    target: &BinanceReconcileTarget,
) -> Result<ParsedBinanceSymbol, ConnectorError> {
    target
        .intent_key
        .validate()
        .map_err(|_| ConnectorError::invalid_config("invalid_binance_reconcile_intent_key"))?;
    let parsed = parse_binance_symbol(scope.product, &target.symbol)?;
    if let Some(order_id) = &target.order_id {
        if !is_safe_identifier(order_id) {
            return Err(ConnectorError::invalid_config("invalid_binance_order_id"));
        }
    }
    Ok(parsed)
}

fn verify_target_scope(
    scope: &Scope,
    target: &BinanceReconcileTarget,
    parsed: &ParsedBinanceSymbol,
) -> Result<(), String> {
    if target.intent_key.account_id != scope.account_ref {
        return Err("binance_reconcile_account_mismatch".to_owned());
    }
    if target.intent_key.instrument_id != parsed.canonical {
        return Err("binance_reconcile_symbol_mismatch".to_owned());
    }
    Ok(())
}

async fn load_ledger_record<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    intent_key: &IntentKey,
    account_ref: &str,
    canonical_symbol: &str,
) -> Result<LedgerRecord, String> {
    let record = match ledger.load_record(intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => return Err("binance_reconcile_intent_not_in_ledger".to_owned()),
        Err(err) => {
            return Err(format!(
                "binance_reconcile_ledger_load_failed:{}",
                err.reason
            ))
        }
    };
    if record.intent_key.account_id != account_ref {
        return Err("binance_reconcile_account_mismatch".to_owned());
    }
    if record.intent_key.instrument_id != canonical_symbol {
        return Err("binance_reconcile_symbol_mismatch".to_owned());
    }
    Ok(record)
}

fn build_reconcile_lookup(
    target: &BinanceReconcileTarget,
    parsed: &ParsedBinanceSymbol,
    record: &LedgerRecord,
) -> Result<BinanceOrderLookup, String> {
    if let Some(order_id) = &target.order_id {
        return Ok(BinanceOrderLookup::by_order_id(
            parsed.canonical.clone(),
            order_id.clone(),
        ));
    }
    if !binance_is_valid_client_id(&record.client_order_id) {
        return Err("binance_reconcile_invalid_ledger_client_order_id".to_owned());
    }
    Ok(BinanceOrderLookup::by_client_order_id(
        parsed.canonical.clone(),
        record.client_order_id.clone(),
    ))
}

async fn fetch_trades_page<C: Clock + ?Sized>(
    transport: &BinanceTransport,
    query: &TradePageQuery<'_>,
    cursor: Option<String>,
    clock: &C,
    deadline: Deadline,
) -> Observed<Page<BinanceTradeFill>> {
    let limit_str = BINANCE_TRADES_PAGE_LIMIT.to_string();
    let mut params = vec![
        ("symbol", query.parsed.native.as_str()),
        ("orderId", query.order_id),
        ("limit", limit_str.as_str()),
    ];
    if let Some(from_id) = cursor.as_deref() {
        params.push(("fromId", from_id));
    }
    let (payload, observed_at) = match transport
        .send_signed(
            query.scope.product,
            query.scope.mode,
            query.path,
            &params,
            clock,
            deadline,
        )
        .await
    {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => return Observed::Unknown { reason: err.reason },
        Err(err) => {
            return Observed::Unknown {
                reason: err.to_string(),
            };
        }
    };
    let items = match parse_my_trades_array(
        &payload,
        query.scope.product,
        query.parsed,
        Some(query.order_id),
    ) {
        Observed::Known(rows) => rows,
        Observed::Unknown { reason } => return Observed::Unknown { reason },
    };
    if items.len() < BINANCE_TRADES_PAGE_LIMIT {
        return Observed::Known(Page {
            items,
            end: true,
            next_cursor: None,
            observed_at,
        });
    }
    let Some(next_id) = next_from_id_cursor(&items) else {
        return Observed::Unknown {
            reason: "binance_reconcile_invalid_trade_cursor".to_owned(),
        };
    };
    Observed::Known(Page {
        items,
        end: false,
        next_cursor: Some(next_id),
        observed_at,
    })
}

fn next_from_id_cursor(items: &[BinanceTradeFill]) -> Option<String> {
    let mut max_id = 0_u64;
    for item in items {
        let parsed = item.trade_id.parse::<u64>().ok()?;
        if parsed > max_id {
            max_id = parsed;
        }
    }
    max_id.checked_add(1).map(|v| v.to_string())
}
