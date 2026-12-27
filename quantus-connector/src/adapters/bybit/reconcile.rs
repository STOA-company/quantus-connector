//! Read-only Bybit V5 order reconciliation across order status + paginated `/v5/execution/list`.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use rust_decimal::Decimal;

use crate::{
    adapters::bybit::{
        http::{validate_bybit_read_scope, BybitTransport},
        read_order_parse::{parse_executions_page, ParsedBybitFill},
        read_orders::fetch_bybit_order_status,
        reconcile_eval::evaluate_bybit_reconcile,
        types::{
            is_valid_order_link_id, parse_bybit_symbol, product_category, BybitOrderLookup,
            BybitOrderStatusSnapshot, BybitReconcileTarget, ParsedBybitSymbol,
        },
    },
    core::{is_safe_identifier, parse_strict_decimal, ConnectorError, Scope},
    order::{IntentKey, LedgerRecord, OrderLedgerPort},
    page::{collect_pages, Page},
    reconcile::ReconcileSnapshot,
};

pub(crate) const BYBIT_EXECUTION_LIST_PATH: &str = "/v5/execution/list";

struct ExecutionPageQuery<'a> {
    scope: &'a Scope,
    category: &'a str,
    native_symbol: &'a str,
    order_id: &'a str,
}

pub(crate) async fn reconcile_bybit_order<L, C>(
    transport: &BybitTransport,
    scope: &Scope,
    target: &BybitReconcileTarget,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    validate_bybit_read_scope(scope)?;
    let parsed_symbol = validate_reconcile_target(scope, target)?;
    if let Err(reason) = verify_target_scope(scope, target, &parsed_symbol) {
        return Ok(Observed::Unknown { reason });
    }
    let record = match load_ledger_record(
        ledger,
        &target.intent_key,
        &scope.account_ref,
        &parsed_symbol.canonical,
    )
    .await
    {
        Ok(rec) => rec,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let lookup = match build_reconcile_lookup(target, &parsed_symbol, &record) {
        Ok(lkp) => lkp,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let order = match fetch_bybit_order_status(transport, scope, &lookup, clock, deadline).await? {
        Observed::Known(snap) => snap,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    if let Err(reason) = verify_order_within_intent_qty(&record, &order) {
        return Ok(Observed::Unknown { reason });
    }
    let query = ExecutionPageQuery {
        scope,
        category: product_category(scope.product)?,
        native_symbol: &order.native_symbol,
        order_id: &order.order_id,
    };
    let fills_pages = match collect_pages(transport.max_pages, |cursor| {
        fetch_executions_page(transport, &query, cursor, clock, deadline)
    })
    .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let total_pages = fills_pages.pages_fetched.saturating_add(1);
    let snapshot = match evaluate_bybit_reconcile(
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
            reason: format!("bybit_reconcile_ledger_save_failed:{}", err.reason),
        });
    }
    Ok(Observed::Known(snapshot))
}

fn verify_target_scope(
    scope: &Scope,
    target: &BybitReconcileTarget,
    parsed_symbol: &ParsedBybitSymbol,
) -> Result<(), String> {
    if target.intent_key.account_id != scope.account_ref {
        return Err("bybit_reconcile_account_mismatch".to_owned());
    }
    if target.intent_key.instrument_id != parsed_symbol.canonical {
        return Err("bybit_reconcile_symbol_mismatch".to_owned());
    }
    Ok(())
}

fn validate_reconcile_target(
    scope: &Scope,
    target: &BybitReconcileTarget,
) -> Result<ParsedBybitSymbol, ConnectorError> {
    target
        .intent_key
        .validate()
        .map_err(|_| ConnectorError::invalid_config("invalid_bybit_reconcile_intent_key"))?;
    let parsed = parse_bybit_symbol(scope.product, &target.symbol)?;
    if let Some(order_id) = &target.order_id {
        if !is_safe_identifier(order_id) {
            return Err(ConnectorError::invalid_config("invalid_bybit_order_id"));
        }
    }
    Ok(parsed)
}

async fn load_ledger_record<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    intent_key: &IntentKey,
    account_ref: &str,
    canonical_symbol: &str,
) -> Result<LedgerRecord, String> {
    let record = match ledger.load_record(intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => return Err("bybit_reconcile_intent_not_in_ledger".to_owned()),
        Err(err) => return Err(format!("bybit_reconcile_ledger_load_failed:{}", err.reason)),
    };
    if record.intent_key.account_id != account_ref {
        return Err("bybit_reconcile_account_mismatch".to_owned());
    }
    if record.intent_key.instrument_id != canonical_symbol {
        return Err("bybit_reconcile_symbol_mismatch".to_owned());
    }
    if record.intent_key.side != intent_key.side {
        return Err("bybit_reconcile_side_mismatch".to_owned());
    }
    Ok(record)
}

fn build_reconcile_lookup(
    target: &BybitReconcileTarget,
    parsed_symbol: &ParsedBybitSymbol,
    record: &LedgerRecord,
) -> Result<BybitOrderLookup, String> {
    if let Some(order_id) = &target.order_id {
        return Ok(BybitOrderLookup::by_order_id(
            parsed_symbol.canonical.clone(),
            order_id.clone(),
        ));
    }
    if !is_valid_order_link_id(&record.client_order_id) {
        return Err("bybit_reconcile_invalid_ledger_order_link_id".to_owned());
    }
    Ok(BybitOrderLookup::by_order_link_id(
        parsed_symbol.canonical.clone(),
        record.client_order_id.clone(),
    ))
}

fn verify_order_within_intent_qty(
    record: &LedgerRecord,
    order: &BybitOrderStatusSnapshot,
) -> Result<(), String> {
    if order.side != record.intent_key.side {
        return Err("bybit_reconcile_side_mismatch".to_owned());
    }
    let requested = parse_strict_decimal(&record.requested_qty.value())
        .filter(|val| *val > Decimal::ZERO)
        .ok_or_else(|| "bybit_reconcile_corrupt_ledger_requested_qty".to_owned())?;
    let accepted = parse_strict_decimal(&order.qty.value())
        .filter(|val| *val > Decimal::ZERO)
        .ok_or_else(|| "bybit_reconcile_invalid_accepted_qty".to_owned())?;
    if accepted > requested {
        return Err("bybit_reconcile_accepted_qty_exceeds_intent".to_owned());
    }
    Ok(())
}

async fn fetch_executions_page<C: Clock + ?Sized>(
    transport: &BybitTransport,
    query: &ExecutionPageQuery<'_>,
    cursor: Option<String>,
    clock: &C,
    deadline: Deadline,
) -> Observed<Page<ParsedBybitFill>> {
    let mut params = vec![
        ("category", query.category),
        ("symbol", query.native_symbol),
        ("orderId", query.order_id),
        ("limit", "100"),
    ];
    if let Some(cur) = cursor.as_deref() {
        params.push(("cursor", cur));
    }
    match transport
        .signed_get(
            query.scope.mode,
            BYBIT_EXECUTION_LIST_PATH,
            &params,
            clock,
            deadline,
        )
        .await
    {
        Ok(Ok((env, observed_at))) => parse_executions_page(&env, query.scope.product, observed_at),
        Ok(Err(err)) => Observed::Unknown { reason: err.reason },
        Err(err) => Observed::Unknown {
            reason: err.to_string(),
        },
    }
}
