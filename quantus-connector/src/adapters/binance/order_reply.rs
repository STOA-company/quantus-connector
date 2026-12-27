//! Strict wire response parsers for Binance order, cancel, and conditional algo endpoints.
use qb_http_client::StatusCode;
use serde_json::{Map, Value};

use crate::adapters::binance::{
    errors::{
        classify_non_ok_response, extract_binance_error_code, is_definite_write_rejection,
        sanitize_binance_token, sanitized_rejection_reason, BinanceErrorKind,
    },
    json::parse_json_reject_duplicate_keys,
    order_outcomes::{
        BinanceAlgoDispatchOutcome, BinanceCancelAlgoOutcome, BinanceCancelOutcome,
        BinanceOrderDispatchOutcome,
    },
    read_parse_helpers::parse_id_value,
};

pub(crate) fn parse_create_order_response(
    status: StatusCode,
    raw_body: &[u8],
    expected_native: &str,
    expected_client_id: &str,
) -> BinanceOrderDispatchOutcome {
    if status != StatusCode::OK {
        return match classify_write_failure(status, raw_body) {
            Ok((code, error_kind, reason)) => BinanceOrderDispatchOutcome::Rejected {
                code,
                error_kind,
                reason,
            },
            Err(reason) => BinanceOrderDispatchOutcome::Unknown { reason },
        };
    }
    let payload = match parse_ok_write_object(raw_body) {
        Ok(obj) => obj,
        Err(reason) => return BinanceOrderDispatchOutcome::Unknown { reason },
    };
    if let Some(sym) = payload.get("symbol").and_then(Value::as_str) {
        if sym != expected_native {
            return BinanceOrderDispatchOutcome::Unknown {
                reason: "binance_order_response_symbol_mismatch".to_owned(),
            };
        }
    }
    let order_id = match parse_id_value(payload.get("orderId"), "binance_order_missing_order_id") {
        Ok(id) => id,
        Err(reason) => return BinanceOrderDispatchOutcome::Unknown { reason },
    };
    if let Some(echo) = payload
        .get("clientOrderId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if echo != expected_client_id {
            return BinanceOrderDispatchOutcome::Unknown {
                reason: "binance_order_response_client_id_mismatch".to_owned(),
            };
        }
    }
    BinanceOrderDispatchOutcome::Accepted {
        order_id,
        client_order_id: expected_client_id.to_owned(),
    }
}

pub(crate) fn parse_cancel_order_response(
    status: StatusCode,
    raw_body: &[u8],
    expected_native: &str,
    expected_order_id: &str,
) -> BinanceCancelOutcome {
    if status != StatusCode::OK {
        return match classify_write_failure(status, raw_body) {
            Ok((code, error_kind, reason)) => BinanceCancelOutcome::Rejected {
                code,
                error_kind,
                reason,
            },
            Err(reason) => BinanceCancelOutcome::Unknown { reason },
        };
    }
    let payload = match parse_ok_write_object(raw_body) {
        Ok(obj) => obj,
        Err(reason) => return BinanceCancelOutcome::Unknown { reason },
    };
    if let Some(sym) = payload.get("symbol").and_then(Value::as_str) {
        if sym != expected_native {
            return BinanceCancelOutcome::Unknown {
                reason: "binance_cancel_response_symbol_mismatch".to_owned(),
            };
        }
    }
    let order_id = match parse_id_value(payload.get("orderId"), "binance_cancel_missing_order_id") {
        Ok(id) => id,
        Err(reason) => return BinanceCancelOutcome::Unknown { reason },
    };
    if order_id != expected_order_id {
        return BinanceCancelOutcome::Unknown {
            reason: "binance_cancel_response_order_id_mismatch".to_owned(),
        };
    }
    let client_order_id = payload
        .get("origClientOrderId")
        .or_else(|| payload.get("clientOrderId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    BinanceCancelOutcome::CancelPendingReconcile {
        order_id,
        client_order_id,
    }
}

pub(crate) fn parse_attached_exit_response(
    status: StatusCode,
    raw_body: &[u8],
    expected_client_algo_id: &str,
    parent_client_order_id: &str,
) -> BinanceAlgoDispatchOutcome {
    if status != StatusCode::OK {
        return match classify_write_failure(status, raw_body) {
            Ok((code, error_kind, reason)) => BinanceAlgoDispatchOutcome::Rejected {
                code,
                error_kind,
                reason,
            },
            Err(reason) => BinanceAlgoDispatchOutcome::Unknown { reason },
        };
    }
    let payload = match parse_ok_write_object(raw_body) {
        Ok(obj) => obj,
        Err(reason) => return BinanceAlgoDispatchOutcome::Unknown { reason },
    };
    let algo_id = match parse_id_value(payload.get("algoId"), "binance_algo_missing_id") {
        Ok(id) => id,
        Err(reason) => return BinanceAlgoDispatchOutcome::Unknown { reason },
    };
    if let Some(echo) = payload
        .get("clientAlgoId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if echo != expected_client_algo_id {
            return BinanceAlgoDispatchOutcome::Unknown {
                reason: "binance_algo_response_client_id_mismatch".to_owned(),
            };
        }
    }
    let algo_status = payload
        .get("algoStatus")
        .and_then(Value::as_str)
        .map(sanitize_binance_token)
        .unwrap_or_else(|| "NEW".to_owned());
    BinanceAlgoDispatchOutcome::Accepted {
        algo_id,
        client_algo_id: expected_client_algo_id.to_owned(),
        parent_client_order_id: parent_client_order_id.to_owned(),
        algo_status,
    }
}

pub(crate) fn parse_cancel_algo_response(
    status: StatusCode,
    raw_body: &[u8],
    expected_algo_id: &str,
) -> BinanceCancelAlgoOutcome {
    if status != StatusCode::OK {
        return match classify_write_failure(status, raw_body) {
            Ok((code, error_kind, reason)) => BinanceCancelAlgoOutcome::Rejected {
                code,
                error_kind,
                reason,
            },
            Err(reason) => BinanceCancelAlgoOutcome::Unknown { reason },
        };
    }
    let payload = match parse_ok_write_object(raw_body) {
        Ok(obj) => obj,
        Err(reason) => return BinanceCancelAlgoOutcome::Unknown { reason },
    };
    let algo_id = match parse_id_value(payload.get("algoId"), "binance_cancel_algo_missing_id") {
        Ok(id) => id,
        Err(reason) => return BinanceCancelAlgoOutcome::Unknown { reason },
    };
    if algo_id != expected_algo_id {
        return BinanceCancelAlgoOutcome::Unknown {
            reason: "binance_cancel_algo_id_mismatch".to_owned(),
        };
    }
    if !is_algo_cancel_code_ok(payload.get("code")) {
        return BinanceCancelAlgoOutcome::Unknown {
            reason: "binance_cancel_algo_unexpected_code".to_owned(),
        };
    }
    let client_algo_id = payload
        .get("clientAlgoId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    BinanceCancelAlgoOutcome::CancelPendingReconcile {
        algo_id,
        client_algo_id,
    }
}

fn is_algo_cancel_code_ok(raw: Option<&Value>) -> bool {
    match raw {
        None | Some(Value::Null) => true,
        Some(Value::Number(n)) => n.as_i64() == Some(200),
        Some(Value::String(s)) => s == "200",
        Some(Value::Bool(_) | Value::Array(_) | Value::Object(_)) => false,
    }
}

fn parse_ok_write_object(raw_body: &[u8]) -> Result<Map<String, Value>, String> {
    let payload = parse_json_reject_duplicate_keys(raw_body)?;
    if let Some(code) = extract_binance_error_code(&payload) {
        return Err(format!("binance_ok_status_error_{code}"));
    }
    payload
        .as_object()
        .cloned()
        .ok_or_else(|| "binance_write_response_not_object".to_owned())
}

fn classify_write_failure(
    status: StatusCode,
    raw_body: &[u8],
) -> Result<(i64, BinanceErrorKind, String), String> {
    let wire_err = classify_non_ok_response(status, raw_body);
    if let Some(code) = wire_err.code {
        if is_definite_write_rejection(status, wire_err.kind) {
            return Ok((
                code,
                wire_err.kind,
                sanitized_rejection_reason(code, wire_err.kind),
            ));
        }
    }
    Err(wire_err.reason)
}
