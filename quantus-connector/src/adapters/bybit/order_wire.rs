//! Bybit V5 order/cancel wire JSON serialization, strict post-serialization re-verification, and response parsing.
use qb_http_client::StatusCode;
use serde_json::{Map, Value};

use crate::{
    adapters::bybit::{
        errors::{unwrap_bybit_envelope, BybitErrorKind},
        json::parse_json_reject_duplicate_keys,
        order::{
            BybitCancelOrderRequest, BybitCancelOutcome, BybitNewOrderRequest,
            BybitOrderDispatchOutcome, BybitOrderError,
        },
        order_fingerprint::{map_connector_error, resolve_spot_market_unit},
        types::{is_valid_order_link_id, product_category, ParsedBybitSymbol},
    },
    core::{is_safe_identifier, Product, Scope},
    order::{OrderSide, OrderType, TimeInForce},
};

pub(crate) const BYBIT_CREATE_ORDER_PATH: &str = "/v5/order/create";
pub(crate) const BYBIT_CANCEL_ORDER_PATH: &str = "/v5/order/cancel";

pub(crate) struct PreparedNewOrderWire {
    pub(crate) raw_json: String,
    pub(crate) expected_category: &'static str,
    pub(crate) expected_native: String,
    pub(crate) expected_order_link_id: String,
}

pub(crate) struct PreparedCancelWire {
    pub(crate) raw_json: String,
    pub(crate) expected_category: &'static str,
    pub(crate) expected_native: String,
    pub(crate) expected_order_id: String,
}

pub(crate) fn serialize_and_verify_new_order(
    scope: &Scope,
    parsed: &ParsedBybitSymbol,
    request: &BybitNewOrderRequest,
    effective_order_link_id: &str,
) -> Result<PreparedNewOrderWire, BybitOrderError> {
    let category = product_category(scope.product).map_err(map_connector_error)?;
    let mut map = Map::new();
    map.insert("category".to_owned(), Value::String(category.to_owned()));
    map.insert("symbol".to_owned(), Value::String(parsed.native.clone()));
    map.insert(
        "side".to_owned(),
        Value::String(side_wire_str(request.side).to_owned()),
    );
    map.insert(
        "orderType".to_owned(),
        Value::String(order_type_wire_str(request.order_type).to_owned()),
    );
    map.insert(
        "qty".to_owned(),
        Value::String(request.qty.normalize().to_string()),
    );
    map.insert(
        "orderLinkId".to_owned(),
        Value::String(effective_order_link_id.to_owned()),
    );
    apply_order_type_fields(scope.product, request, &mut map)?;
    if request.reduce_only {
        map.insert("reduceOnly".to_owned(), Value::Bool(true));
    }
    apply_attached_tpsl(request, &mut map);

    let raw_json = serde_json::to_string(&Value::Object(map))
        .map_err(|_| BybitOrderError::pre_send_rejected("bybit_order_serialize_failed"))?;
    let prepared = PreparedNewOrderWire {
        raw_json,
        expected_category: category,
        expected_native: parsed.native.clone(),
        expected_order_link_id: effective_order_link_id.to_owned(),
    };
    verify_new_order_wire(&prepared)?;
    Ok(prepared)
}

fn verify_wire_object(
    raw_json: &str,
    expected_category: &str,
    expected_native: &str,
    prefix: &str,
) -> Result<Map<String, Value>, BybitOrderError> {
    let payload = parse_json_reject_duplicate_keys(raw_json.as_bytes())
        .map_err(BybitOrderError::pre_send_rejected)?;
    let Some(obj) = payload.as_object() else {
        return Err(BybitOrderError::pre_send_rejected(format!(
            "{prefix}_body_not_object"
        )));
    };
    if obj.get("category").and_then(Value::as_str) != Some(expected_category) {
        return Err(BybitOrderError::pre_send_rejected(format!(
            "{prefix}_wire_category_mismatch"
        )));
    }
    if obj.get("symbol").and_then(Value::as_str) != Some(expected_native) {
        return Err(BybitOrderError::pre_send_rejected(format!(
            "{prefix}_wire_symbol_mismatch"
        )));
    }
    Ok(obj.clone())
}

pub(crate) fn verify_new_order_wire(
    prepared: &PreparedNewOrderWire,
) -> Result<(), BybitOrderError> {
    let obj = verify_wire_object(
        &prepared.raw_json,
        prepared.expected_category,
        &prepared.expected_native,
        "bybit_order",
    )?;
    match obj.get("orderLinkId").and_then(Value::as_str) {
        Some(link_id)
            if link_id == prepared.expected_order_link_id && is_valid_order_link_id(link_id) => {}
        _ => {
            return Err(BybitOrderError::pre_send_rejected(
                "bybit_order_wire_order_link_id_mismatch",
            ));
        }
    }
    if obj.contains_key("market_reference_price") || obj.contains_key("marketReferencePrice") {
        return Err(BybitOrderError::pre_send_rejected(
            "bybit_order_wire_forbids_reference_price",
        ));
    }
    Ok(())
}

pub(crate) fn serialize_and_verify_cancel_order(
    scope: &Scope,
    parsed: &ParsedBybitSymbol,
    request: &BybitCancelOrderRequest,
) -> Result<PreparedCancelWire, BybitOrderError> {
    let category = product_category(scope.product).map_err(map_connector_error)?;
    let mut map = Map::new();
    map.insert("category".to_owned(), Value::String(category.to_owned()));
    map.insert("symbol".to_owned(), Value::String(parsed.native.clone()));
    map.insert(
        "orderId".to_owned(),
        Value::String(request.order_id.clone()),
    );
    if let Some(link_id) = &request.order_link_id {
        map.insert("orderLinkId".to_owned(), Value::String(link_id.clone()));
    }
    let raw_json = serde_json::to_string(&Value::Object(map))
        .map_err(|_| BybitOrderError::pre_send_rejected("bybit_cancel_serialize_failed"))?;
    let prepared = PreparedCancelWire {
        raw_json,
        expected_category: category,
        expected_native: parsed.native.clone(),
        expected_order_id: request.order_id.clone(),
    };
    verify_cancel_order_wire(&prepared)?;
    Ok(prepared)
}

pub(crate) fn verify_cancel_order_wire(
    prepared: &PreparedCancelWire,
) -> Result<(), BybitOrderError> {
    let obj = verify_wire_object(
        &prepared.raw_json,
        prepared.expected_category,
        &prepared.expected_native,
        "bybit_cancel",
    )?;
    if obj.get("orderId").and_then(Value::as_str) != Some(prepared.expected_order_id.as_str()) {
        return Err(BybitOrderError::pre_send_rejected(
            "bybit_cancel_wire_order_id_mismatch",
        ));
    }
    Ok(())
}

pub(crate) fn parse_create_order_response(
    status: StatusCode,
    raw_body: &[u8],
    expected_order_link_id: &str,
) -> BybitOrderDispatchOutcome {
    let env = match unwrap_bybit_envelope(status, raw_body) {
        Ok(env) => env,
        Err(wire_err) => {
            return match classify_rejected_wire_error(wire_err) {
                Ok((ret_code, ret_msg, error_kind)) => BybitOrderDispatchOutcome::Rejected {
                    ret_code,
                    ret_msg,
                    error_kind,
                },
                Err(reason) => BybitOrderDispatchOutcome::Unknown { reason },
            };
        }
    };
    let Some(order_id) = env
        .result
        .get("orderId")
        .and_then(Value::as_str)
        .filter(|id| is_safe_identifier(id))
    else {
        return BybitOrderDispatchOutcome::Unknown {
            reason: "bybit_order_missing_order_id".to_owned(),
        };
    };
    if let Some(echo_link) = env
        .result
        .get("orderLinkId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        if echo_link != expected_order_link_id {
            return BybitOrderDispatchOutcome::Unknown {
                reason: "bybit_order_response_order_link_id_mismatch".to_owned(),
            };
        }
    }
    BybitOrderDispatchOutcome::Accepted {
        order_id: order_id.to_owned(),
        order_link_id: expected_order_link_id.to_owned(),
    }
}

pub(crate) fn parse_cancel_order_response(
    status: StatusCode,
    raw_body: &[u8],
    expected_order_id: &str,
) -> BybitCancelOutcome {
    let env = match unwrap_bybit_envelope(status, raw_body) {
        Ok(env) => env,
        Err(wire_err) => {
            return match classify_rejected_wire_error(wire_err) {
                Ok((ret_code, ret_msg, error_kind)) => BybitCancelOutcome::Rejected {
                    ret_code,
                    ret_msg,
                    error_kind,
                },
                Err(reason) => BybitCancelOutcome::Unknown { reason },
            };
        }
    };
    let Some(order_id) = env
        .result
        .get("orderId")
        .and_then(Value::as_str)
        .filter(|id| is_safe_identifier(id))
    else {
        return BybitCancelOutcome::Unknown {
            reason: "bybit_cancel_missing_order_id".to_owned(),
        };
    };
    if order_id != expected_order_id {
        return BybitCancelOutcome::Unknown {
            reason: "bybit_cancel_response_order_id_mismatch".to_owned(),
        };
    }
    let order_link_id = env
        .result
        .get("orderLinkId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    BybitCancelOutcome::CancelPendingReconcile {
        order_id: order_id.to_owned(),
        order_link_id,
    }
}

fn classify_rejected_wire_error(
    wire_err: crate::adapters::bybit::errors::BybitWireError,
) -> Result<(i64, String, BybitErrorKind), String> {
    match wire_err.kind {
        BybitErrorKind::DuplicateOrder | BybitErrorKind::Unknown => Err(wire_err.reason),
        BybitErrorKind::InsufficientBalance
        | BybitErrorKind::AuthRejected
        | BybitErrorKind::OrderNotFound
        | BybitErrorKind::RateLimited => match wire_err.ret_code {
            Some(ret_code) => Ok((ret_code, wire_err.ret_msg, wire_err.kind)),
            None => Err(wire_err.reason),
        },
    }
}

fn apply_order_type_fields(
    product: Product,
    request: &BybitNewOrderRequest,
    map: &mut Map<String, Value>,
) -> Result<(), BybitOrderError> {
    match request.order_type {
        OrderType::Limit => {
            let px = request.price.ok_or_else(|| {
                BybitOrderError::pre_send_rejected("bybit_limit_order_requires_price")
            })?;
            let tif = match request.time_in_force.unwrap_or(TimeInForce::Gtc) {
                TimeInForce::Gtc => "GTC",
                TimeInForce::Ioc => "IOC",
                TimeInForce::Fok => "FOK",
                TimeInForce::Day => {
                    return Err(BybitOrderError::pre_send_rejected(
                        "bybit_unsupported_time_in_force",
                    ));
                }
            };
            map.insert(
                "price".to_owned(),
                Value::String(px.normalize().to_string()),
            );
            map.insert("timeInForce".to_owned(), Value::String(tif.to_owned()));
        }
        OrderType::Market => {
            if product == Product::Spot {
                let unit = resolve_spot_market_unit(request.side, request.market_unit);
                map.insert(
                    "marketUnit".to_owned(),
                    Value::String(unit.as_wire_str().to_owned()),
                );
            }
        }
    }
    Ok(())
}

fn apply_attached_tpsl(request: &BybitNewOrderRequest, map: &mut Map<String, Value>) {
    if request.tp_px.is_none() && request.sl_px.is_none() {
        return;
    }
    map.insert("tpslMode".to_owned(), Value::String("Partial".to_owned()));
    map.insert(
        "tpTriggerBy".to_owned(),
        Value::String("LastPrice".to_owned()),
    );
    map.insert(
        "slTriggerBy".to_owned(),
        Value::String("LastPrice".to_owned()),
    );
    if let Some(tp) = request.tp_px {
        map.insert(
            "takeProfit".to_owned(),
            Value::String(tp.normalize().to_string()),
        );
        map.insert("tpOrderType".to_owned(), Value::String("Market".to_owned()));
    }
    if let Some(sl) = request.sl_px {
        map.insert(
            "stopLoss".to_owned(),
            Value::String(sl.normalize().to_string()),
        );
        map.insert("slOrderType".to_owned(), Value::String("Market".to_owned()));
    }
}

fn side_wire_str(side: OrderSide) -> &'static str {
    match side {
        OrderSide::Buy => "Buy",
        OrderSide::Sell => "Sell",
    }
}

fn order_type_wire_str(order_type: OrderType) -> &'static str {
    match order_type {
        OrderType::Limit => "Limit",
        OrderType::Market => "Market",
    }
}
