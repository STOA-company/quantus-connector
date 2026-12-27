//! Bybit V5 `retCode` classification and strict JSON envelope unwrapping.
use qb_http_client::StatusCode;
use serde_json::{Map, Value};

use crate::adapters::{
    bybit::json::parse_json_reject_duplicate_keys, krw_common::redact::redact_credentials,
};

/// Classified Bybit V5 error category mapped strictly from `retCode` or transport status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BybitErrorKind {
    InsufficientBalance,
    AuthRejected,
    OrderNotFound,
    DuplicateOrder,
    RateLimited,
    Unknown,
}

impl BybitErrorKind {
    pub fn as_code_str(self) -> &'static str {
        match self {
            Self::InsufficientBalance => "insufficient_balance",
            Self::AuthRejected => "auth_rejected",
            Self::OrderNotFound => "order_not_found",
            Self::DuplicateOrder => "duplicate_order",
            Self::RateLimited => "rate_limited",
            Self::Unknown => "unknown",
        }
    }
}

/// Parsed Bybit V5 API or HTTP error carrying classified error kind and sanitized message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BybitWireError {
    pub(crate) kind: BybitErrorKind,
    pub(crate) ret_code: Option<i64>,
    pub(crate) ret_msg: String,
    pub(crate) reason: String,
}

/// Unwrapped Bybit V5 `retCode == 0` envelope.
pub(crate) struct BybitEnvelope {
    pub(crate) result: Map<String, Value>,
    pub(crate) time_ms: Option<i64>,
}

/// Maps a Bybit V5 `retCode` to a deterministic [`BybitErrorKind`].
pub(crate) fn classify_ret_code(ret_code: i64) -> BybitErrorKind {
    match ret_code {
        110007 | 110004 | 110012 => BybitErrorKind::InsufficientBalance,
        10003 | 10004 | 10010 => BybitErrorKind::AuthRejected,
        110001 | 170213 => BybitErrorKind::OrderNotFound,
        110072 | 170141 => BybitErrorKind::DuplicateOrder,
        10006 => BybitErrorKind::RateLimited,
        _ => BybitErrorKind::Unknown,
    }
}

pub(crate) fn sanitize_bybit_text(raw: &str, max_len: usize) -> String {
    let printable: String = raw.chars().filter(|ch| !ch.is_control()).collect();
    redact_credentials(&printable)
        .chars()
        .take(max_len)
        .collect::<String>()
        .trim()
        .to_owned()
}

pub(crate) fn sanitize_bybit_code(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '_' || *ch == '-')
        .take(32)
        .collect();
    if clean.is_empty() {
        "unknown".to_owned()
    } else {
        clean
    }
}

/// Parses a Bybit V5 response body (rejecting duplicate JSON keys) and unwraps `retCode == 0`.
pub(crate) fn unwrap_bybit_envelope(
    status: StatusCode,
    raw_body: &[u8],
) -> Result<BybitEnvelope, BybitWireError> {
    if status.is_server_error() {
        return Err(unknown_wire_error(format!(
            "bybit_http_status_{}",
            status.as_u16()
        )));
    }
    let payload = match parse_json_reject_duplicate_keys(raw_body) {
        Ok(val) => val,
        Err(reason) => {
            if status != StatusCode::OK {
                return Err(classify_http_without_retcode(status));
            }
            return Err(unknown_wire_error(reason));
        }
    };
    let Some(obj) = payload.as_object() else {
        return Err(if status != StatusCode::OK {
            classify_http_without_retcode(status)
        } else {
            unknown_wire_error("bybit_non_object_payload".to_owned())
        });
    };
    let Some(ret_code) = parse_ret_code(obj.get("retCode")) else {
        return Err(if status != StatusCode::OK {
            classify_http_without_retcode(status)
        } else {
            unknown_wire_error("bybit_missing_or_invalid_ret_code".to_owned())
        });
    };
    if ret_code != 0 {
        return Err(build_ret_code_error(status, ret_code, obj.get("retMsg")));
    }
    if status != StatusCode::OK {
        return Err(unknown_wire_error(format!(
            "bybit_http_status_{}",
            status.as_u16()
        )));
    }
    let Some(result) = obj.get("result").and_then(Value::as_object).cloned() else {
        return Err(unknown_wire_error("bybit_missing_result_object".to_owned()));
    };
    let time_ms = parse_optional_time_ms(obj.get("time"));
    Ok(BybitEnvelope { result, time_ms })
}

fn parse_ret_code(raw: Option<&Value>) -> Option<i64> {
    match raw {
        Some(Value::Number(num)) => num.as_i64(),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            let unsigned = trimmed.strip_prefix('-').unwrap_or(trimmed);
            if unsigned.is_empty() || !unsigned.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            trimmed.parse::<i64>().ok()
        }
        Some(Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_)) | None => None,
    }
}

fn parse_optional_time_ms(raw: Option<&Value>) -> Option<i64> {
    match raw {
        Some(Value::Number(num)) => num.as_i64().filter(|val| *val > 0),
        Some(Value::String(text)) => {
            if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            text.parse::<i64>().ok().filter(|val| *val > 0)
        }
        Some(Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_)) | None => None,
    }
}

fn build_ret_code_error(
    status: StatusCode,
    ret_code: i64,
    raw_msg: Option<&Value>,
) -> BybitWireError {
    let kind = classify_ret_code(ret_code);
    // Signature failures echo `origin_string[<timestamp><api key><window><params>]`.
    let ret_msg = raw_msg
        .and_then(Value::as_str)
        .map(|s| s.split("origin_string").next().unwrap_or_default())
        .map(|s| sanitize_bybit_text(s, 128))
        .unwrap_or_default();
    let reason = if status == StatusCode::OK {
        format!("bybit_ret_{ret_code}_{}", kind.as_code_str())
    } else {
        format!(
            "bybit_http_{}_ret_{ret_code}_{}",
            status.as_u16(),
            kind.as_code_str()
        )
    };
    BybitWireError {
        kind,
        ret_code: Some(ret_code),
        ret_msg,
        reason,
    }
}

fn classify_http_without_retcode(status: StatusCode) -> BybitWireError {
    let kind = if status == StatusCode::TOO_MANY_REQUESTS {
        BybitErrorKind::RateLimited
    } else {
        BybitErrorKind::Unknown
    };
    BybitWireError {
        kind,
        ret_code: None,
        ret_msg: String::new(),
        reason: format!("bybit_http_status_{}", status.as_u16()),
    }
}

fn unknown_wire_error(reason: String) -> BybitWireError {
    BybitWireError {
        kind: BybitErrorKind::Unknown,
        ret_code: None,
        ret_msg: String::new(),
        reason,
    }
}
