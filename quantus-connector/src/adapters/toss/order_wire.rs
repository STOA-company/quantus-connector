//! Toss order/cancel wire JSON serialization, post-serialization re-verification, and reply parsing.
use qb_http_client::StatusCode;
use serde_json::{Map, Value};

use crate::{
    adapters::toss::{
        errors::{classify_toss_write_http_error, unwrap_toss_ok_result, TossWriteHttpError},
        json::parse_json_reject_duplicate_keys,
        order::{
            TossCancelOutcome, TossNewOrderRequest, TossOrderDispatchOutcome, TossOrderError,
            TossOrderKind,
        },
        types::format_toss_decimal,
    },
    core::is_safe_identifier,
};

pub(crate) const TOSS_CREATE_ORDER_PATH: &str = "/api/v1/orders";

pub(crate) fn toss_cancel_order_path(order_id: &str) -> Result<String, TossOrderError> {
    if !is_safe_identifier(order_id) {
        return Err(TossOrderError::pre_send_rejected("invalid_toss_order_id"));
    }
    Ok(format!("/api/v1/orders/{order_id}/cancel"))
}

pub(crate) struct PreparedTossOrderWire {
    pub(crate) raw_json: String,
    pub(crate) expected_symbol: String,
    pub(crate) expected_client_order_id: String,
    pub(crate) is_amount_based: bool,
    pub(crate) is_market: bool,
}

pub(crate) fn serialize_and_verify_toss_new_order(
    request: &TossNewOrderRequest,
    client_order_id: &str,
) -> Result<PreparedTossOrderWire, TossOrderError> {
    if !is_valid_toss_client_order_id(client_order_id) {
        return Err(TossOrderError::pre_send_rejected(
            "invalid_toss_client_order_id",
        ));
    }
    let mut map = Map::new();
    map.insert("symbol".to_owned(), Value::String(request.symbol.clone()));
    map.insert(
        "side".to_owned(),
        Value::String(request.side.as_wire_str().to_owned()),
    );
    map.insert(
        "clientOrderId".to_owned(),
        Value::String(client_order_id.to_owned()),
    );
    let (is_amount_based, is_market) = match request.kind {
        TossOrderKind::Limit { quantity, price } => {
            map.insert("orderType".to_owned(), Value::String("LIMIT".to_owned()));
            map.insert("quantity".to_owned(), Value::String(quantity.to_string()));
            map.insert(
                "price".to_owned(),
                Value::String(format_toss_decimal(price)),
            );
            map.insert("timeInForce".to_owned(), Value::String("DAY".to_owned()));
            (false, false)
        }
        TossOrderKind::Market { quantity } => {
            map.insert("orderType".to_owned(), Value::String("MARKET".to_owned()));
            map.insert("quantity".to_owned(), Value::String(quantity.to_string()));
            map.insert("timeInForce".to_owned(), Value::String("DAY".to_owned()));
            (false, true)
        }
        TossOrderKind::AmountMarketBuy { order_amount } => {
            map.insert("orderType".to_owned(), Value::String("MARKET".to_owned()));
            map.insert(
                "orderAmount".to_owned(),
                Value::String(format_toss_decimal(order_amount)),
            );
            (true, true)
        }
        TossOrderKind::FractionalMarketSell { fractional_qty } => {
            map.insert("orderType".to_owned(), Value::String("MARKET".to_owned()));
            map.insert(
                "quantity".to_owned(),
                Value::String(format_toss_decimal(fractional_qty)),
            );
            map.insert("timeInForce".to_owned(), Value::String("DAY".to_owned()));
            (false, true)
        }
        TossOrderKind::Close { .. } => {
            return Err(TossOrderError::pre_send_rejected(
                "toss_close_order_unsupported",
            ));
        }
    };
    let raw_json = serde_json::to_string(&Value::Object(map))
        .map_err(|_| TossOrderError::pre_send_rejected("toss_order_serialize_failed"))?;
    let prepared = PreparedTossOrderWire {
        raw_json,
        expected_symbol: request.symbol.clone(),
        expected_client_order_id: client_order_id.to_owned(),
        is_amount_based,
        is_market,
    };
    verify_toss_new_order_wire(&prepared)?;
    Ok(prepared)
}

pub(crate) fn verify_toss_new_order_wire(
    prepared: &PreparedTossOrderWire,
) -> Result<(), TossOrderError> {
    let payload = parse_json_reject_duplicate_keys(prepared.raw_json.as_bytes())
        .map_err(TossOrderError::pre_send_rejected)?;
    let Some(obj) = payload.as_object() else {
        return Err(TossOrderError::pre_send_rejected(
            "toss_order_body_not_object",
        ));
    };
    if obj.get("symbol").and_then(Value::as_str) != Some(prepared.expected_symbol.as_str()) {
        return Err(TossOrderError::pre_send_rejected(
            "toss_order_wire_symbol_mismatch",
        ));
    }
    if obj.get("clientOrderId").and_then(Value::as_str)
        != Some(prepared.expected_client_order_id.as_str())
    {
        return Err(TossOrderError::pre_send_rejected(
            "toss_order_wire_client_order_id_mismatch",
        ));
    }
    if obj.contains_key("market_reference_price") || obj.contains_key("marketReferencePrice") {
        return Err(TossOrderError::pre_send_rejected(
            "toss_order_wire_forbids_reference_price",
        ));
    }
    if obj.get("timeInForce").and_then(Value::as_str) == Some("CLS") {
        return Err(TossOrderError::pre_send_rejected(
            "toss_close_order_unsupported",
        ));
    }
    if prepared.is_amount_based {
        if !obj.contains_key("orderAmount")
            || obj.contains_key("quantity")
            || obj.contains_key("price")
            || obj.contains_key("timeInForce")
        {
            return Err(TossOrderError::pre_send_rejected(
                "toss_amount_order_wire_shape_invalid",
            ));
        }
    } else if !obj.contains_key("quantity") || obj.contains_key("orderAmount") {
        return Err(TossOrderError::pre_send_rejected(
            "toss_quantity_order_wire_shape_invalid",
        ));
    }
    if prepared.is_market && obj.contains_key("price") {
        return Err(TossOrderError::pre_send_rejected(
            "toss_market_order_wire_forbids_price",
        ));
    }
    Ok(())
}

pub(crate) fn parse_toss_create_order_response(
    status: StatusCode,
    raw_body: &[u8],
    expected_client_order_id: &str,
) -> TossOrderDispatchOutcome {
    if !matches!(status, StatusCode::OK | StatusCode::CREATED) {
        return match classify_toss_write_http_error(status, raw_body) {
            TossWriteHttpError::Rejected { status_code, code } => {
                TossOrderDispatchOutcome::Rejected { status_code, code }
            }
            TossWriteHttpError::Unknown { reason } => TossOrderDispatchOutcome::Unknown { reason },
        };
    }
    let result = match unwrap_toss_ok_result(status, raw_body, true) {
        Ok(val) => val,
        Err(reason) => return TossOrderDispatchOutcome::Unknown { reason },
    };
    let Some(obj) = result.as_object() else {
        return TossOrderDispatchOutcome::Unknown {
            reason: "toss_order_response_not_object".to_owned(),
        };
    };
    let Some(order_id) = obj
        .get("orderId")
        .and_then(Value::as_str)
        .filter(|id| is_safe_identifier(id))
    else {
        return TossOrderDispatchOutcome::Unknown {
            reason: "toss_order_response_missing_order_id".to_owned(),
        };
    };
    match obj.get("clientOrderId") {
        None | Some(Value::Null) => {}
        Some(Value::String(echo)) if echo.is_empty() || echo == expected_client_order_id => {}
        Some(
            Value::Bool(_)
            | Value::Number(_)
            | Value::String(_)
            | Value::Array(_)
            | Value::Object(_),
        ) => {
            return TossOrderDispatchOutcome::Unknown {
                reason: "toss_order_response_client_order_id_mismatch".to_owned(),
            };
        }
    }
    TossOrderDispatchOutcome::Accepted {
        order_id: order_id.to_owned(),
        client_order_id: expected_client_order_id.to_owned(),
    }
}

pub(crate) fn parse_toss_cancel_order_response(
    status: StatusCode,
    raw_body: &[u8],
    original_order_id: &str,
) -> TossCancelOutcome {
    if !matches!(status, StatusCode::OK | StatusCode::CREATED) {
        return match classify_toss_write_http_error(status, raw_body) {
            TossWriteHttpError::Rejected { status_code, code } => {
                TossCancelOutcome::Rejected { status_code, code }
            }
            TossWriteHttpError::Unknown { reason } => TossCancelOutcome::Unknown { reason },
        };
    }
    let result = match unwrap_toss_ok_result(status, raw_body, true) {
        Ok(val) => val,
        Err(reason) => return TossCancelOutcome::Unknown { reason },
    };
    let Some(obj) = result.as_object() else {
        return TossCancelOutcome::Unknown {
            reason: "toss_cancel_response_not_object".to_owned(),
        };
    };
    let ack_order_id = match obj.get("orderId") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if is_safe_identifier(id) => Some(id.clone()),
        Some(_) => {
            return TossCancelOutcome::Unknown {
                reason: "toss_cancel_response_invalid_order_id".to_owned(),
            };
        }
    };
    let Some(ack_status) = obj.get("status").and_then(Value::as_str) else {
        return TossCancelOutcome::Unknown {
            reason: "toss_cancel_response_missing_status".to_owned(),
        };
    };
    if !matches!(ack_status, "CANCELLED" | "CANCELED" | "CANCEL_SUBMITTED") {
        return TossCancelOutcome::Unknown {
            reason: "toss_cancel_response_unacknowledged_status".to_owned(),
        };
    }
    TossCancelOutcome::CancelPendingReconcile {
        order_id: original_order_id.to_owned(),
        ack_order_id,
        ack_status: ack_status.to_owned(),
    }
}

fn is_valid_toss_client_order_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 36
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
