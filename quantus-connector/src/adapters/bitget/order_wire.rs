//! Bitget V2 (Classic) & V3 (UTA) order/cancel wire JSON serialization, re-verification, and parsing.
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::bitget::{
        json::parse_json_reject_duplicate_keys,
        order::{BitgetCancelOrderRequest, BitgetNewOrderRequest, BitgetOrderError},
        order_fingerprint::map_connector_error,
        types::{
            bitget_format_plain_decimal, bitget_is_valid_client_oid, uta_category,
            BitgetMarginMode, BitgetOrderUnit, ParsedBitgetSymbol,
        },
    },
    core::{Product, Scope},
    order::{OrderSide, OrderType, TimeInForce},
};

pub(crate) const BITGET_SPOT_PLACE_ORDER_PATH: &str = "/api/v2/spot/trade/place-order";
pub(crate) const BITGET_MIX_PLACE_ORDER_PATH: &str = "/api/v2/mix/order/place-order";
pub(crate) const BITGET_SPOT_CANCEL_ORDER_PATH: &str = "/api/v2/spot/trade/cancel-order";
pub(crate) const BITGET_MIX_CANCEL_ORDER_PATH: &str = "/api/v2/mix/order/cancel-order";
pub(crate) const BITGET_UTA_PLACE_ORDER_PATH: &str = "/api/v3/trade/place-order";
pub(crate) const BITGET_UTA_CANCEL_ORDER_PATH: &str = "/api/v3/trade/cancel-order";

pub(crate) struct PreparedNewOrderWire {
    pub(crate) path: &'static str,
    pub(crate) raw_json: String,
    pub(crate) expected_native: String,
    pub(crate) expected_client_oid: String,
    pub(crate) used_uta_v3: bool,
    pub(crate) unit: BitgetOrderUnit,
    pub(crate) requested_qty: Decimal,
    pub(crate) attached_exits_pending: bool,
}

pub(crate) struct PreparedCancelWire {
    pub(crate) path: &'static str,
    pub(crate) raw_json: String,
    pub(crate) expected_order_id: String,
    pub(crate) used_uta_v3: bool,
}

pub(crate) fn serialize_new_order_v2(
    scope: &Scope,
    product_type: &str,
    parsed: &ParsedBitgetSymbol,
    request: &BitgetNewOrderRequest,
    effective_client_oid: &str,
) -> Result<PreparedNewOrderWire, BitgetOrderError> {
    let mut map = Map::new();
    map.insert("symbol".to_owned(), Value::String(parsed.native.clone()));
    let path = match scope.product {
        Product::Linear => {
            map.insert(
                "productType".to_owned(),
                Value::String(product_type.to_owned()),
            );
            map.insert(
                "marginMode".to_owned(),
                Value::String(request.margin_mode.as_wire_str().to_owned()),
            );
            map.insert("marginCoin".to_owned(), Value::String("USDT".to_owned()));
            if request.reduce_only {
                map.insert("reduceOnly".to_owned(), Value::String("YES".to_owned()));
            }
            BITGET_MIX_PLACE_ORDER_PATH
        }
        Product::Spot => BITGET_SPOT_PLACE_ORDER_PATH,
        Product::Future | Product::Option => {
            return Err(BitgetOrderError::pre_send_rejected(
                "unsupported_bitget_product",
            ));
        }
    };
    map.insert(
        "size".to_owned(),
        Value::String(bitget_format_plain_decimal(request.qty)),
    );
    map.insert(
        "side".to_owned(),
        Value::String(side_wire_str(request.side).to_owned()),
    );
    map.insert(
        "orderType".to_owned(),
        Value::String(order_type_wire_str(request.order_type).to_owned()),
    );
    if request.order_type == OrderType::Limit {
        let px = request.price.ok_or_else(|| {
            BitgetOrderError::pre_send_rejected("bitget_limit_order_requires_price")
        })?;
        map.insert(
            "force".to_owned(),
            Value::String(tif_wire_str(request.time_in_force)?.to_owned()),
        );
        map.insert(
            "price".to_owned(),
            Value::String(bitget_format_plain_decimal(px)),
        );
    }
    map.insert(
        "clientOid".to_owned(),
        Value::String(effective_client_oid.to_owned()),
    );
    finalize_new_order_wire(
        path,
        map,
        scope.product,
        parsed,
        request,
        effective_client_oid,
        false,
    )
}

pub(crate) fn serialize_new_order_v3(
    scope: &Scope,
    parsed: &ParsedBitgetSymbol,
    request: &BitgetNewOrderRequest,
    effective_client_oid: &str,
) -> Result<PreparedNewOrderWire, BitgetOrderError> {
    if request.tp_px.is_some() || request.sl_px.is_some() {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_uta_attached_exits_unsupported",
        ));
    }
    if request.margin_mode == BitgetMarginMode::Isolated {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_uta_isolated_margin_unsupported",
        ));
    }
    let category = uta_category(scope.product).map_err(map_connector_error)?;
    let mut map = Map::new();
    map.insert("category".to_owned(), Value::String(category.to_owned()));
    map.insert("symbol".to_owned(), Value::String(parsed.native.clone()));
    map.insert(
        "qty".to_owned(),
        Value::String(bitget_format_plain_decimal(request.qty)),
    );
    map.insert(
        "side".to_owned(),
        Value::String(side_wire_str(request.side).to_owned()),
    );
    map.insert(
        "orderType".to_owned(),
        Value::String(order_type_wire_str(request.order_type).to_owned()),
    );
    map.insert(
        "clientOid".to_owned(),
        Value::String(effective_client_oid.to_owned()),
    );
    if scope.product == Product::Linear {
        map.insert("marginMode".to_owned(), Value::String("crossed".to_owned()));
        if request.reduce_only {
            // Bitget UTA v3 uses lowercase `"yes"` (distinct from Classic v2 `"YES"`).
            map.insert("reduceOnly".to_owned(), Value::String("yes".to_owned()));
        }
    }
    if request.order_type == OrderType::Limit {
        let px = request.price.ok_or_else(|| {
            BitgetOrderError::pre_send_rejected("bitget_limit_order_requires_price")
        })?;
        map.insert(
            "timeInForce".to_owned(),
            Value::String(tif_wire_str(request.time_in_force)?.to_owned()),
        );
        map.insert(
            "price".to_owned(),
            Value::String(bitget_format_plain_decimal(px)),
        );
    }
    finalize_new_order_wire(
        BITGET_UTA_PLACE_ORDER_PATH,
        map,
        scope.product,
        parsed,
        request,
        effective_client_oid,
        true,
    )
}

fn finalize_new_order_wire(
    path: &'static str,
    map: Map<String, Value>,
    product: Product,
    parsed: &ParsedBitgetSymbol,
    request: &BitgetNewOrderRequest,
    effective_client_oid: &str,
    used_uta_v3: bool,
) -> Result<PreparedNewOrderWire, BitgetOrderError> {
    let raw_json = serde_json::to_string(&Value::Object(map))
        .map_err(|_| BitgetOrderError::pre_send_rejected("bitget_order_serialize_failed"))?;
    let unit = BitgetOrderUnit::for_order(product, request.order_type, request.side);
    let prepared = PreparedNewOrderWire {
        path,
        raw_json,
        expected_native: parsed.native.clone(),
        expected_client_oid: effective_client_oid.to_owned(),
        used_uta_v3,
        unit,
        requested_qty: request.qty.normalize(),
        attached_exits_pending: !used_uta_v3
            && (request.tp_px.is_some() || request.sl_px.is_some()),
    };
    verify_new_order_wire(&prepared)?;
    Ok(prepared)
}

pub(crate) fn verify_new_order_wire(
    prepared: &PreparedNewOrderWire,
) -> Result<(), BitgetOrderError> {
    let payload = parse_json_reject_duplicate_keys(prepared.raw_json.as_bytes())
        .map_err(BitgetOrderError::pre_send_rejected)?;
    let Some(obj) = payload.as_object() else {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_order_body_not_object",
        ));
    };
    if obj.get("symbol").and_then(Value::as_str) != Some(prepared.expected_native.as_str()) {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_order_wire_symbol_mismatch",
        ));
    }
    match obj.get("clientOid").and_then(Value::as_str) {
        Some(cid) if cid == prepared.expected_client_oid && bitget_is_valid_client_oid(cid) => {}
        _ => {
            return Err(BitgetOrderError::pre_send_rejected(
                "bitget_order_wire_client_oid_mismatch",
            ));
        }
    }
    if obj.contains_key("market_reference_price") || obj.contains_key("marketReferencePrice") {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_order_wire_forbids_reference_price",
        ));
    }
    Ok(())
}

pub(crate) fn serialize_cancel_order_v2(
    scope: &Scope,
    product_type: &str,
    parsed: &ParsedBitgetSymbol,
    request: &BitgetCancelOrderRequest,
) -> Result<PreparedCancelWire, BitgetOrderError> {
    let mut map = Map::new();
    let path = match scope.product {
        Product::Linear => {
            map.insert(
                "productType".to_owned(),
                Value::String(product_type.to_owned()),
            );
            BITGET_MIX_CANCEL_ORDER_PATH
        }
        Product::Spot => BITGET_SPOT_CANCEL_ORDER_PATH,
        Product::Future | Product::Option => {
            return Err(BitgetOrderError::pre_send_rejected(
                "unsupported_bitget_product",
            ));
        }
    };
    map.insert("symbol".to_owned(), Value::String(parsed.native.clone()));
    map.insert(
        "orderId".to_owned(),
        Value::String(request.order_id.clone()),
    );
    finalize_cancel_wire(path, map, &request.order_id, false)
}

pub(crate) fn serialize_cancel_order_v3(
    scope: &Scope,
    request: &BitgetCancelOrderRequest,
) -> Result<PreparedCancelWire, BitgetOrderError> {
    let category = uta_category(scope.product).map_err(map_connector_error)?;
    let mut map = Map::new();
    map.insert("category".to_owned(), Value::String(category.to_owned()));
    map.insert(
        "orderId".to_owned(),
        Value::String(request.order_id.clone()),
    );
    finalize_cancel_wire(BITGET_UTA_CANCEL_ORDER_PATH, map, &request.order_id, true)
}

fn finalize_cancel_wire(
    path: &'static str,
    map: Map<String, Value>,
    expected_order_id: &str,
    used_uta_v3: bool,
) -> Result<PreparedCancelWire, BitgetOrderError> {
    let raw_json = serde_json::to_string(&Value::Object(map))
        .map_err(|_| BitgetOrderError::pre_send_rejected("bitget_cancel_serialize_failed"))?;
    let prepared = PreparedCancelWire {
        path,
        raw_json,
        expected_order_id: expected_order_id.to_owned(),
        used_uta_v3,
    };
    verify_cancel_order_wire(&prepared)?;
    Ok(prepared)
}

pub(crate) fn verify_cancel_order_wire(
    prepared: &PreparedCancelWire,
) -> Result<(), BitgetOrderError> {
    let payload = parse_json_reject_duplicate_keys(prepared.raw_json.as_bytes())
        .map_err(BitgetOrderError::pre_send_rejected)?;
    let Some(obj) = payload.as_object() else {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_cancel_body_not_object",
        ));
    };
    if obj.get("orderId").and_then(Value::as_str) != Some(prepared.expected_order_id.as_str()) {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_cancel_wire_order_id_mismatch",
        ));
    }
    Ok(())
}

pub(crate) use crate::adapters::bitget::order_reply::{
    classify_write_wire_error, map_cancel_wire_error, map_order_wire_error,
    parse_cancel_order_response, parse_place_order_response, uta_incompatibility_rejection,
    WriteFailureClass,
};

pub(crate) fn side_wire_str(side: OrderSide) -> &'static str {
    match side {
        OrderSide::Buy => "buy",
        OrderSide::Sell => "sell",
    }
}

fn order_type_wire_str(order_type: OrderType) -> &'static str {
    match order_type {
        OrderType::Limit => "limit",
        OrderType::Market => "market",
    }
}

fn tif_wire_str(tif: Option<TimeInForce>) -> Result<&'static str, BitgetOrderError> {
    match tif.unwrap_or(TimeInForce::Gtc) {
        TimeInForce::Gtc => Ok("gtc"),
        TimeInForce::Ioc => Ok("ioc"),
        TimeInForce::Fok => Ok("fok"),
        TimeInForce::Day => Err(BitgetOrderError::pre_send_rejected(
            "bitget_unsupported_time_in_force",
        )),
    }
}
