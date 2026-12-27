//! OKX V5 single, batch, and cancel JSON wire serialization.
use std::collections::BTreeSet;

use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::{
        okx::OkxSpotTdMode,
        okx_auth::{is_valid_broker_code, is_valid_cl_ord_id, is_valid_inst_id},
        okx_order::{
            OkxAttachAlgoOrder, OkxCancelOrderRequest, OkxNewOrderRequest, OkxOrderError,
            OkxOrderMarketSpec, OkxOrderType, OkxSpotTgtCcy,
        },
        okx_order_fingerprint::okx_batch_row_cl_ord_id,
        okx_order_json::parse_json_reject_duplicate_keys,
    },
    core::is_clean_text,
    order::{IntentKey, OrderSide},
};

pub(crate) const OKX_SINGLE_ORDER_PATH: &str = "/api/v5/trade/order";
pub(crate) const OKX_BATCH_ORDERS_PATH: &str = "/api/v5/trade/batch-orders";
pub(crate) const OKX_CANCEL_ORDER_PATH: &str = "/api/v5/trade/cancel-order";
pub(crate) const OKX_MAX_BATCH_SIZE: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OkxBatchQtyUnit {
    SpotBaseCcy,
    SpotQuoteCcy,
    SwapContracts,
}

fn row_qty_unit(req: &OkxNewOrderRequest) -> OkxBatchQtyUnit {
    match req.market_spec {
        OkxOrderMarketSpec::Swap { .. } => OkxBatchQtyUnit::SwapContracts,
        OkxOrderMarketSpec::Spot { tgt_ccy } => match req.order_type {
            OkxOrderType::Limit | OkxOrderType::Ioc => OkxBatchQtyUnit::SpotBaseCcy,
            OkxOrderType::Market => match resolve_spot_market_tgt_ccy(req.side, tgt_ccy) {
                OkxSpotTgtCcy::BaseCcy => OkxBatchQtyUnit::SpotBaseCcy,
                OkxSpotTgtCcy::QuoteCcy => OkxBatchQtyUnit::SpotQuoteCcy,
            },
        },
    }
}

/// Ensures every row in an OKX batch shares the same `inst_id` and `sz` unit so summed
/// `requested_qty` is dimensionally well-defined.
pub(crate) fn validate_batch_homogeneity(
    requests: &[OkxNewOrderRequest],
) -> Result<(), OkxOrderError> {
    let Some(first) = requests.first() else {
        return Err(OkxOrderError::pre_send_rejected("okx_batch_empty"));
    };
    if requests.len() > OKX_MAX_BATCH_SIZE {
        return Err(OkxOrderError::pre_send_rejected("okx_batch_too_large"));
    }
    let expected_unit = row_qty_unit(first);
    for req in requests.iter().skip(1) {
        if req.inst_id != first.inst_id || row_qty_unit(req) != expected_unit {
            return Err(OkxOrderError::pre_send_rejected(
                "okx_batch_heterogeneous_unit_or_inst",
            ));
        }
    }
    Ok(())
}

/// Resolves deterministic per-row `clOrdId`s and rejects any invalid or duplicate row IDs.
pub(crate) fn resolve_batch_cl_ord_ids(
    intent_key: &IntentKey,
    requests: &[OkxNewOrderRequest],
) -> Result<Vec<String>, OkxOrderError> {
    let mut seen = BTreeSet::new();
    let mut resolved = Vec::with_capacity(requests.len());
    for (idx, req) in requests.iter().enumerate() {
        let cl_id = match &req.cl_ord_id {
            Some(explicit) => {
                if !is_valid_cl_ord_id(explicit) {
                    return Err(OkxOrderError::pre_send_rejected("invalid_okx_cl_ord_id"));
                }
                explicit.clone()
            }
            None => okx_batch_row_cl_ord_id(intent_key, idx),
        };
        if !seen.insert(cl_id.clone()) {
            return Err(OkxOrderError::pre_send_rejected(
                "okx_batch_duplicate_cl_ord_id",
            ));
        }
        resolved.push(cl_id);
    }
    Ok(resolved)
}

pub(crate) fn serialize_single_order(
    request: &OkxNewOrderRequest,
    spot_td_mode: Option<OkxSpotTdMode>,
    broker_code: &str,
    effective_cl_ord_id: Option<&str>,
) -> Result<Vec<u8>, OkxOrderError> {
    if !is_valid_broker_code(broker_code) {
        return Err(OkxOrderError::pre_send_rejected("invalid_okx_broker_code"));
    }
    let map = build_order_object(
        request,
        spot_td_mode,
        Some(broker_code),
        effective_cl_ord_id,
    )?;
    serde_json::to_vec(&Value::Object(map))
        .map_err(|_| OkxOrderError::pre_send_rejected("okx_order_serialize_failed"))
}

pub(crate) fn serialize_batch_orders(
    requests: &[OkxNewOrderRequest],
    spot_td_mode: Option<OkxSpotTdMode>,
    broker_code: &str,
    effective_cl_ord_ids: Option<&[String]>,
) -> Result<Vec<u8>, OkxOrderError> {
    if !is_valid_broker_code(broker_code) {
        return Err(OkxOrderError::pre_send_rejected("invalid_okx_broker_code"));
    }
    validate_batch_homogeneity(requests)?;
    if let Some(ids) = effective_cl_ord_ids {
        if ids.len() != requests.len() {
            return Err(OkxOrderError::pre_send_rejected(
                "okx_batch_cl_ord_id_length_mismatch",
            ));
        }
    }
    let mut seen = BTreeSet::new();
    let mut rows = Vec::with_capacity(requests.len());
    for (idx, request) in requests.iter().enumerate() {
        let override_id = effective_cl_ord_ids.and_then(|ids| ids.get(idx).map(String::as_str));
        let obj = build_order_object(request, spot_td_mode, Some(broker_code), override_id)?;
        if let Some(cl_id) = obj.get("clOrdId").and_then(Value::as_str) {
            if !seen.insert(cl_id.to_owned()) {
                return Err(OkxOrderError::pre_send_rejected(
                    "okx_batch_duplicate_cl_ord_id",
                ));
            }
        }
        rows.push(Value::Object(obj));
    }
    serde_json::to_vec(&Value::Array(rows))
        .map_err(|_| OkxOrderError::pre_send_rejected("okx_batch_serialize_failed"))
}

/// Builds one order object; `tag` is left out of the wire when it is `None`.
pub(crate) fn build_order_object(
    request: &OkxNewOrderRequest,
    spot_td_mode: Option<OkxSpotTdMode>,
    tag: Option<&str>,
    effective_cl_ord_id: Option<&str>,
) -> Result<Map<String, Value>, OkxOrderError> {
    if request.caller_tag_override.is_some() {
        return Err(OkxOrderError::pre_send_rejected(
            "okx_caller_tag_override_forbidden",
        ));
    }
    if !is_valid_inst_id(&request.inst_id) {
        return Err(OkxOrderError::pre_send_rejected("invalid_okx_inst_id"));
    }
    if request.sz <= Decimal::ZERO {
        return Err(OkxOrderError::pre_send_rejected("non_positive_okx_sz"));
    }
    let mut map = Map::new();
    map.insert("instId".to_owned(), Value::String(request.inst_id.clone()));
    apply_market_spec(request, spot_td_mode, &mut map)?;
    map.insert(
        "side".to_owned(),
        Value::String(side_wire_str(request.side).to_owned()),
    );
    map.insert(
        "ordType".to_owned(),
        Value::String(request.order_type.as_wire_str().to_owned()),
    );
    map.insert(
        "sz".to_owned(),
        Value::String(request.sz.normalize().to_string()),
    );
    apply_price_and_cl_ord_id(request, effective_cl_ord_id, &mut map)?;
    apply_attach_algo_ords(&request.attach_algo_ords, &mut map)?;
    if let Some(tag) = tag {
        map.insert("tag".to_owned(), Value::String(tag.to_owned()));
    }
    Ok(map)
}

fn apply_market_spec(
    request: &OkxNewOrderRequest,
    spot_td_mode: Option<OkxSpotTdMode>,
    map: &mut Map<String, Value>,
) -> Result<(), OkxOrderError> {
    match &request.market_spec {
        OkxOrderMarketSpec::Spot { tgt_ccy } => {
            if request.inst_id.ends_with("-SWAP") {
                return Err(OkxOrderError::pre_send_rejected(
                    "okx_spot_order_cannot_use_swap_inst_id",
                ));
            }
            let Some(td_mode) = spot_td_mode else {
                return Err(OkxOrderError::pre_send_rejected(
                    "okx_spot_missing_measured_acct_lv",
                ));
            };
            map.insert(
                "tdMode".to_owned(),
                Value::String(td_mode.as_wire_str().to_owned()),
            );
            apply_spot_tgt_ccy(request.order_type, request.side, *tgt_ccy, map)
        }
        OkxOrderMarketSpec::Swap {
            margin_mode,
            reduce_only,
            pos_side,
        } => {
            if !request.inst_id.ends_with("-SWAP") {
                return Err(OkxOrderError::pre_send_rejected(
                    "okx_swap_order_requires_swap_inst_id",
                ));
            }
            map.insert(
                "tdMode".to_owned(),
                Value::String(margin_mode.as_wire_str().to_owned()),
            );
            if *reduce_only {
                map.insert("reduceOnly".to_owned(), Value::String("true".to_owned()));
            }
            if let Some(ps) = pos_side {
                map.insert(
                    "posSide".to_owned(),
                    Value::String(ps.as_wire_str().to_owned()),
                );
            }
            Ok(())
        }
    }
}

pub(crate) fn resolve_spot_market_tgt_ccy(
    side: OrderSide,
    tgt_ccy: Option<OkxSpotTgtCcy>,
) -> OkxSpotTgtCcy {
    tgt_ccy.unwrap_or(match side {
        OrderSide::Buy => OkxSpotTgtCcy::QuoteCcy,
        OrderSide::Sell => OkxSpotTgtCcy::BaseCcy,
    })
}

fn apply_spot_tgt_ccy(
    order_type: OkxOrderType,
    side: OrderSide,
    tgt_ccy: Option<OkxSpotTgtCcy>,
    map: &mut Map<String, Value>,
) -> Result<(), OkxOrderError> {
    match order_type {
        OkxOrderType::Market => {
            let resolved = resolve_spot_market_tgt_ccy(side, tgt_ccy);
            map.insert(
                "tgtCcy".to_owned(),
                Value::String(resolved.as_wire_str().to_owned()),
            );
            Ok(())
        }
        OkxOrderType::Limit | OkxOrderType::Ioc => {
            if tgt_ccy.is_some() {
                return Err(OkxOrderError::pre_send_rejected(
                    "okx_tgt_ccy_only_for_spot_market",
                ));
            }
            Ok(())
        }
    }
}

fn apply_price_and_cl_ord_id(
    request: &OkxNewOrderRequest,
    effective_cl_ord_id: Option<&str>,
    map: &mut Map<String, Value>,
) -> Result<(), OkxOrderError> {
    match request.order_type {
        OkxOrderType::Limit | OkxOrderType::Ioc => {
            if request.market_reference_px.is_some() {
                return Err(OkxOrderError::pre_send_rejected(
                    "okx_priced_order_forbids_reference_px",
                ));
            }
            let Some(px) = request.px else {
                return Err(OkxOrderError::pre_send_rejected(
                    "okx_limit_or_ioc_requires_px",
                ));
            };
            if px <= Decimal::ZERO {
                return Err(OkxOrderError::pre_send_rejected("non_positive_okx_px"));
            }
            map.insert("px".to_owned(), Value::String(px.normalize().to_string()));
        }
        OkxOrderType::Market => {
            if request.px.is_some() {
                return Err(OkxOrderError::pre_send_rejected(
                    "okx_market_order_forbids_px",
                ));
            }
            let is_quote_ccy = matches!(
                request.market_spec,
                OkxOrderMarketSpec::Spot { tgt_ccy }
                    if resolve_spot_market_tgt_ccy(request.side, tgt_ccy)
                        == OkxSpotTgtCcy::QuoteCcy
            );
            if is_quote_ccy && request.market_reference_px.is_some() {
                return Err(OkxOrderError::pre_send_rejected(
                    "okx_quote_ccy_market_forbids_reference_px",
                ));
            }
        }
    }
    if let Some(raw_cl) = &request.cl_ord_id {
        if !is_valid_cl_ord_id(raw_cl) {
            return Err(OkxOrderError::pre_send_rejected("invalid_okx_cl_ord_id"));
        }
    }
    if let Some(cl_ord_id) = effective_cl_ord_id.or(request.cl_ord_id.as_deref()) {
        if !is_valid_cl_ord_id(cl_ord_id) {
            return Err(OkxOrderError::pre_send_rejected("invalid_okx_cl_ord_id"));
        }
        map.insert("clOrdId".to_owned(), Value::String(cl_ord_id.to_owned()));
    }
    Ok(())
}

fn apply_attach_algo_ords(
    attached: &[OkxAttachAlgoOrder],
    map: &mut Map<String, Value>,
) -> Result<(), OkxOrderError> {
    if attached.is_empty() {
        return Ok(());
    }
    let mut rows = Vec::with_capacity(attached.len());
    for item in attached {
        if item.tp_trigger_px.is_none() && item.sl_trigger_px.is_none() {
            return Err(OkxOrderError::pre_send_rejected(
                "okx_attach_algo_requires_tp_or_sl",
            ));
        }
        let mut algo = Map::new();
        if let Some(tp) = item.tp_trigger_px {
            if tp <= Decimal::ZERO {
                return Err(OkxOrderError::pre_send_rejected(
                    "non_positive_okx_tp_trigger_px",
                ));
            }
            algo.insert(
                "tpTriggerPx".to_owned(),
                Value::String(tp.normalize().to_string()),
            );
            algo.insert("tpOrdPx".to_owned(), Value::String("-1".to_owned()));
        }
        if let Some(sl) = item.sl_trigger_px {
            if sl <= Decimal::ZERO {
                return Err(OkxOrderError::pre_send_rejected(
                    "non_positive_okx_sl_trigger_px",
                ));
            }
            algo.insert(
                "slTriggerPx".to_owned(),
                Value::String(sl.normalize().to_string()),
            );
            algo.insert("slOrdPx".to_owned(), Value::String("-1".to_owned()));
        }
        rows.push(Value::Object(algo));
    }
    map.insert("attachAlgoOrds".to_owned(), Value::Array(rows));
    Ok(())
}

pub(crate) fn serialize_and_verify_cancel_order(
    request: &OkxCancelOrderRequest,
) -> Result<Vec<u8>, OkxOrderError> {
    if !is_valid_inst_id(&request.inst_id) {
        return Err(OkxOrderError::pre_send_rejected("invalid_okx_inst_id"));
    }
    if request.ord_id.is_none() && request.cl_ord_id.is_none() {
        return Err(OkxOrderError::pre_send_rejected(
            "okx_cancel_requires_ord_id_or_cl_ord_id",
        ));
    }
    let mut map = Map::new();
    map.insert("instId".to_owned(), Value::String(request.inst_id.clone()));
    if let Some(ord_id) = &request.ord_id {
        if !is_clean_text(ord_id) {
            return Err(OkxOrderError::pre_send_rejected("invalid_okx_ord_id"));
        }
        map.insert("ordId".to_owned(), Value::String(ord_id.clone()));
    }
    if let Some(cl_ord_id) = &request.cl_ord_id {
        if !is_valid_cl_ord_id(cl_ord_id) {
            return Err(OkxOrderError::pre_send_rejected("invalid_okx_cl_ord_id"));
        }
        map.insert("clOrdId".to_owned(), Value::String(cl_ord_id.clone()));
    }
    let bytes = serde_json::to_vec(&Value::Object(map))
        .map_err(|_| OkxOrderError::pre_send_rejected("okx_cancel_serialize_failed"))?;
    let reparsed = parse_json_reject_duplicate_keys(&bytes)?;
    if reparsed
        .as_object()
        .is_none_or(|obj| obj.contains_key("tag"))
    {
        return Err(OkxOrderError::pre_send_rejected(
            "okx_cancel_must_not_contain_tag",
        ));
    }
    Ok(bytes)
}

fn side_wire_str(side: OrderSide) -> &'static str {
    match side {
        OrderSide::Buy => "buy",
        OrderSide::Sell => "sell",
    }
}
