//! Read-only Bitget V2/V3 order reconciliation across order status + fills into `OrderLedgerPort`.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::bitget::{
        http::{validate_bitget_read_scope, BitgetTransport},
        read_orders::{fetch_bitget_my_trades_paginated, fetch_bitget_order_status},
        reconcile_eval::{bitget_evaluate_reconcile, BitgetReconcileInput},
        types::{
            bitget_is_valid_client_oid, parse_bitget_symbol, BitgetMyTradesQuery,
            BitgetOrderLookup, BitgetReconcileTarget, ParsedBitgetSymbol,
        },
    },
    core::{is_safe_identifier, ConnectorError, Scope},
    order::{IntentKey, LedgerRecord, OrderLedgerPort},
    reconcile::ReconcileSnapshot,
};

pub(crate) async fn reconcile_bitget_order<L, C>(
    transport: &BitgetTransport,
    scope: &Scope,
    target: &BitgetReconcileTarget,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    validate_bitget_read_scope(scope)?;
    let parsed = validate_reconcile_target(transport, scope, target)?;
    if target.intent_key.account_id != scope.account_ref {
        return Ok(Observed::Unknown {
            reason: "bitget_reconcile_account_mismatch".to_owned(),
        });
    }
    if target.intent_key.instrument_id != parsed.canonical {
        return Ok(Observed::Unknown {
            reason: "bitget_reconcile_symbol_mismatch".to_owned(),
        });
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
    let order = match fetch_bitget_order_status(transport, scope, &lookup, clock, deadline).await? {
        Observed::Known(snap) => snap,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let fills_query = BitgetMyTradesQuery::new(parsed.canonical.clone())
        .with_order_id(order.order_id.clone())
        .with_limit(100);
    let fills_pages =
        match fetch_bitget_my_trades_paginated(transport, scope, &fills_query, clock, deadline)
            .await?
        {
            Observed::Known(pages) => pages,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
    let order_fills: Vec<_> = fills_pages
        .items
        .into_iter()
        .filter(|fill| fill.order_id == order.order_id)
        .collect();
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let eval_input = BitgetReconcileInput {
        account_id: &scope.account_ref,
        product: scope.product,
        demo: transport.demo,
        record: &record,
        order: &order,
        fills: &order_fills,
        pages_fetched: 1usize.saturating_add(fills_pages.pages_fetched),
        last_observed_at: observed_at,
    };
    let snapshot = match bitget_evaluate_reconcile(&eval_input) {
        Observed::Known(snap) => snap,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    if let Err(err) = ledger.save_reconcile(&target.intent_key, &snapshot).await {
        return Ok(Observed::Unknown {
            reason: format!("bitget_reconcile_ledger_save_failed:{}", err.reason),
        });
    }
    Ok(Observed::Known(snapshot))
}

fn validate_reconcile_target(
    transport: &BitgetTransport,
    scope: &Scope,
    target: &BitgetReconcileTarget,
) -> Result<ParsedBitgetSymbol, ConnectorError> {
    target
        .intent_key
        .validate()
        .map_err(|_| ConnectorError::invalid_config("invalid_bitget_reconcile_intent_key"))?;
    let parsed = parse_bitget_symbol(scope.product, transport.demo, &target.symbol)?;
    if let Some(order_id) = &target.order_id {
        if !is_safe_identifier(order_id) {
            return Err(ConnectorError::invalid_config("invalid_bitget_order_id"));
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
        Ok(None) => return Err("bitget_reconcile_intent_not_in_ledger".to_owned()),
        Err(err) => {
            return Err(format!(
                "bitget_reconcile_ledger_load_failed:{}",
                err.reason
            ))
        }
    };
    if record.intent_key.account_id != account_ref {
        return Err("bitget_reconcile_account_mismatch".to_owned());
    }
    if record.intent_key.instrument_id != canonical_symbol {
        return Err("bitget_reconcile_symbol_mismatch".to_owned());
    }
    if record.intent_key.side != intent_key.side {
        return Err("bitget_reconcile_side_mismatch".to_owned());
    }
    Ok(record)
}

fn build_reconcile_lookup(
    target: &BitgetReconcileTarget,
    parsed: &ParsedBitgetSymbol,
    record: &LedgerRecord,
) -> Result<BitgetOrderLookup, String> {
    if let Some(order_id) = &target.order_id {
        return Ok(BitgetOrderLookup::by_order_id(
            parsed.canonical.clone(),
            order_id.clone(),
        ));
    }
    if !bitget_is_valid_client_oid(&record.client_order_id) {
        return Err("bitget_reconcile_invalid_ledger_client_oid".to_owned());
    }
    Ok(BitgetOrderLookup::by_client_oid(
        parsed.canonical.clone(),
        record.client_order_id.clone(),
    ))
}
