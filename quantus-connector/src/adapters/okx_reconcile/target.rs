//! Target validators and query-string builders for OKX V5 order/open-orders/fills reads.
use rust_decimal::Decimal;

use crate::{
    adapters::{
        okx_auth::{is_valid_cl_ord_id, is_valid_inst_id},
        okx_reconcile::{
            OkxOrderLookup, OkxOrderStatusSnapshot, OkxReconcileTarget, OKX_TRADE_FILLS_PATH,
            OKX_TRADE_ORDERS_PENDING_PATH, OKX_TRADE_ORDER_PATH,
        },
    },
    core::{is_safe_identifier, parse_strict_decimal, ConnectorError, Product, Scope},
    order::LedgerRecord,
};

pub(super) fn build_reconcile_lookup(
    target: &OkxReconcileTarget,
    record: &LedgerRecord,
) -> Result<OkxOrderLookup, String> {
    if let Some(ord_id) = &target.ord_id {
        return Ok(OkxOrderLookup::by_ord_id(
            target.inst_id.clone(),
            ord_id.clone(),
        ));
    }
    if !is_valid_cl_ord_id(&record.client_order_id) {
        return Err("okx_reconcile_invalid_ledger_cl_ord_id".to_owned());
    }
    Ok(OkxOrderLookup::by_cl_ord_id(
        target.inst_id.clone(),
        record.client_order_id.clone(),
    ))
}

pub(super) fn verify_order_against_intent(
    record: &LedgerRecord,
    order: &OkxOrderStatusSnapshot,
) -> Result<(), String> {
    if record.intent_key.instrument_id != order.inst_id {
        return Err("okx_reconcile_inst_id_mismatch".to_owned());
    }
    if !record.client_order_id.is_empty()
        && order.cl_ord_id.as_deref() != Some(record.client_order_id.as_str())
    {
        return Err("okx_reconcile_cl_ord_id_mismatch".to_owned());
    }
    let requested = parse_strict_decimal(&record.requested_qty.value())
        .filter(|val| *val > Decimal::ZERO)
        .ok_or_else(|| "okx_reconcile_corrupt_ledger_requested_qty".to_owned())?;
    let accepted = parse_strict_decimal(&order.sz.value())
        .filter(|val| *val > Decimal::ZERO)
        .ok_or_else(|| "okx_reconcile_invalid_accepted_qty".to_owned())?;
    if accepted > requested {
        return Err("okx_reconcile_accepted_qty_exceeds_intent".to_owned());
    }
    Ok(())
}

pub(super) fn validate_order_lookup(
    scope: &Scope,
    lookup: &OkxOrderLookup,
) -> Result<(), ConnectorError> {
    validate_inst_for_product(scope.product, &lookup.inst_id)?;
    if lookup.ord_id.is_none() && lookup.cl_ord_id.is_none() {
        return Err(ConnectorError::invalid_config(
            "okx_order_lookup_requires_id",
        ));
    }
    if lookup
        .ord_id
        .as_deref()
        .is_some_and(|id| !is_safe_identifier(id))
    {
        return Err(ConnectorError::invalid_config("invalid_okx_ord_id"));
    }
    if lookup
        .cl_ord_id
        .as_deref()
        .is_some_and(|id| !is_valid_cl_ord_id(id))
    {
        return Err(ConnectorError::invalid_config("invalid_okx_cl_ord_id"));
    }
    Ok(())
}

pub(super) fn validate_reconcile_target(
    scope: &Scope,
    target: &OkxReconcileTarget,
) -> Result<(), ConnectorError> {
    target
        .intent_key
        .validate()
        .map_err(|_| ConnectorError::invalid_config("invalid_okx_reconcile_intent_key"))?;
    validate_inst_for_product(scope.product, &target.inst_id)?;
    if target
        .ord_id
        .as_deref()
        .is_some_and(|id| !is_safe_identifier(id))
    {
        return Err(ConnectorError::invalid_config("invalid_okx_ord_id"));
    }
    Ok(())
}

pub(super) fn validate_inst_for_product(
    product: Product,
    inst_id: &str,
) -> Result<(), ConnectorError> {
    if !is_valid_inst_id(inst_id) {
        return Err(ConnectorError::invalid_config("invalid_okx_inst_id"));
    }
    match product {
        Product::Spot if inst_id.ends_with("-SWAP") => {
            Err(ConnectorError::unsupported("okx_scope_product_mismatch"))
        }
        Product::Linear if !inst_id.ends_with("-SWAP") => {
            Err(ConnectorError::unsupported("okx_scope_product_mismatch"))
        }
        Product::Spot | Product::Linear => Ok(()),
        Product::Future | Product::Option => {
            Err(ConnectorError::unsupported("unsupported_okx_product"))
        }
    }
}

pub(super) fn build_order_status_target(lookup: &OkxOrderLookup) -> String {
    let mut query = format!("{OKX_TRADE_ORDER_PATH}?instId={}", lookup.inst_id);
    if let Some(ord_id) = &lookup.ord_id {
        query.push_str("&ordId=");
        query.push_str(ord_id);
    }
    if let Some(cl_ord_id) = &lookup.cl_ord_id {
        query.push_str("&clOrdId=");
        query.push_str(cl_ord_id);
    }
    query
}

pub(super) fn build_open_orders_target(
    inst_id: Option<&str>,
    cursor: Option<&str>,
) -> Option<String> {
    let mut query = OKX_TRADE_ORDERS_PENDING_PATH.to_owned();
    let mut sep = '?';
    if let Some(id) = inst_id {
        query.push(sep);
        query.push_str("instId=");
        query.push_str(id);
        sep = '&';
    }
    if let Some(after) = cursor {
        if !is_safe_identifier(after) {
            return None;
        }
        query.push(sep);
        query.push_str("after=");
        query.push_str(after);
    }
    Some(query)
}

pub(super) fn build_fills_target(
    inst_id: &str,
    ord_id: &str,
    cursor: Option<&str>,
) -> Option<String> {
    let mut query = format!("{OKX_TRADE_FILLS_PATH}?instId={inst_id}&ordId={ord_id}");
    if let Some(after) = cursor {
        if !is_safe_identifier(after) {
            return None;
        }
        query.push_str("&after=");
        query.push_str(after);
    }
    Some(query)
}
