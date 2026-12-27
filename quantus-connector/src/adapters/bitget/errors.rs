//! Bitget V2/V3 error code classification, strict envelope unwrapping, and HTTP 429 body preservation.
use qb_http_client::{header::HeaderMap, StatusCode};
use rust_decimal::{prelude::ToPrimitive, Decimal};
use serde_json::{Map, Value};

use crate::{adapters::bitget::json::parse_json_reject_duplicate_keys, core::parse_strict_decimal};

pub(crate) const BITGET_OK_CODE: &str = "00000";
pub(crate) const BITGET_UTA_REJECT_CODE: &str = "40085";

/// Classified Bitget error category mapped strictly from venue `code` or HTTP status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BitgetErrorKind {
    InsufficientBalance,
    AuthRejected,
    OrderNotFound,
    DuplicateOrder,
    RateLimited,
    UnifiedAccountMode,
    /// Per Bitget place-order docs (`40010`, `40725`, `45001`): query by `clientOid`, never resend.
    AmbiguousLookupRequired,
    Unknown,
}

impl BitgetErrorKind {
    pub fn as_code_str(self) -> &'static str {
        match self {
            Self::InsufficientBalance => "insufficient_balance",
            Self::AuthRejected => "auth_rejected",
            Self::OrderNotFound => "order_not_found",
            Self::DuplicateOrder => "duplicate_order",
            Self::RateLimited => "rate_limited",
            Self::UnifiedAccountMode => "unified_account_mode",
            Self::AmbiguousLookupRequired => "ambiguous_lookup_required",
            Self::Unknown => "unknown",
        }
    }
}

/// Preserved HTTP 429 body metadata (keeps venue code, message, and `Retry-After`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitgetRateLimitInfo {
    pub http_status: u16,
    pub code: Option<String>,
    pub message: String,
    pub retry_after_ms: Option<u64>,
}

/// Parsed Bitget API or HTTP wire error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BitgetWireError {
    pub(crate) kind: BitgetErrorKind,
    pub(crate) code: Option<String>,
    pub(crate) msg: String,
    pub(crate) http_status: u16,
    pub(crate) rate_limit: Option<Box<BitgetRateLimitInfo>>,
    pub(crate) reason: String,
}

/// Unwrapped Bitget `code == "00000"` envelope (`data` may be an object, array, or null).
pub(crate) struct BitgetEnvelope {
    pub(crate) data: Value,
    pub(crate) request_time_ms: Option<i64>,
}

/// Maps a Bitget string `code` to a deterministic [`BitgetErrorKind`].
///
/// Matches the reference client (v2 Classic + v3 UTA), keeping `40010`, `40725`, and `45001`
/// explicitly out of definitive rejections (`AmbiguousLookupRequired`).
pub(crate) fn classify_bitget_code(code: &str) -> BitgetErrorKind {
    match code {
        BITGET_UTA_REJECT_CODE => BitgetErrorKind::UnifiedAccountMode,
        "40010" | "40725" | "45001" => BitgetErrorKind::AmbiguousLookupRequired,
        "40711" | "40712" | "40762" | "43012" | "25202" | "25203" => {
            BitgetErrorKind::InsufficientBalance
        }
        "40001" | "40002" | "40003" | "40004" | "40005" | "40006" | "40008" | "40009" | "40011"
        | "40012" | "40037" => BitgetErrorKind::AuthRejected,
        "40109" | "40768" | "43001" | "25204" | "60050" => BitgetErrorKind::OrderNotFound,
        "40786" | "40708" | "43118" | "45034" | "50060" | "25212" => {
            BitgetErrorKind::DuplicateOrder
        }
        "1001" => BitgetErrorKind::RateLimited,
        _ => BitgetErrorKind::Unknown,
    }
}

/// Returns `true` strictly for definitive write rejections; unknown, duplicate, 429, 5xx, timeout,
/// and lookup-required (`40010`/`40725`/`45001`) errors ALWAYS remain `Unknown` (fail-closed).
pub(crate) fn is_definite_write_rejection(err: &BitgetWireError) -> bool {
    let status_allows_reject = err.http_status == 200
        || ((400..500).contains(&err.http_status) && !matches!(err.http_status, 408 | 425 | 429));
    if !status_allows_reject || err.code.is_none() {
        return false;
    }
    matches!(
        err.kind,
        BitgetErrorKind::InsufficientBalance
            | BitgetErrorKind::AuthRejected
            | BitgetErrorKind::OrderNotFound
            | BitgetErrorKind::UnifiedAccountMode
    )
}

pub(crate) fn sanitize_bitget_text(raw: &str, max_len: usize) -> String {
    raw.chars()
        .filter(|ch| !ch.is_control())
        .take(max_len)
        .collect::<String>()
        .trim()
        .to_owned()
}

pub(crate) fn sanitize_bitget_code(raw: &str) -> String {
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

/// Parses a Bitget HTTP response, preserving HTTP 429 body code/msg/Retry-After.
pub(crate) fn unwrap_bitget_envelope(
    status: StatusCode,
    headers: &HeaderMap,
    raw_body: &[u8],
) -> Result<BitgetEnvelope, BitgetWireError> {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Err(build_rate_limit_429_error(headers, raw_body));
    }
    if status.is_server_error() {
        return Err(unknown_wire_error(
            status.as_u16(),
            format!("bitget_http_status_{}", status.as_u16()),
        ));
    }
    let payload = match parse_json_reject_duplicate_keys(raw_body) {
        Ok(val) => val,
        Err(reason) => {
            return Err(unknown_wire_error(
                status.as_u16(),
                if status != StatusCode::OK {
                    format!("bitget_http_status_{}", status.as_u16())
                } else {
                    reason
                },
            ));
        }
    };
    let Some(obj) = payload.as_object() else {
        return Err(unknown_wire_error(
            status.as_u16(),
            if status != StatusCode::OK {
                format!("bitget_http_status_{}", status.as_u16())
            } else {
                "bitget_non_object_payload".to_owned()
            },
        ));
    };
    unwrap_object_envelope(status, obj)
}

fn unwrap_object_envelope(
    status: StatusCode,
    obj: &Map<String, Value>,
) -> Result<BitgetEnvelope, BitgetWireError> {
    let Some(raw_code) = extract_code_string(obj) else {
        return Err(unknown_wire_error(
            status.as_u16(),
            if status != StatusCode::OK {
                format!("bitget_http_status_{}", status.as_u16())
            } else {
                "bitget_missing_or_invalid_code".to_owned()
            },
        ));
    };
    if raw_code != BITGET_OK_CODE {
        return Err(build_code_error(status, &raw_code, obj));
    }
    if status != StatusCode::OK {
        return Err(unknown_wire_error(
            status.as_u16(),
            format!("bitget_http_status_{}", status.as_u16()),
        ));
    }
    let data = obj.get("data").cloned().unwrap_or(Value::Null);
    let request_time_ms = parse_optional_time_ms(obj.get("requestTime"));
    Ok(BitgetEnvelope {
        data,
        request_time_ms,
    })
}

fn build_code_error(
    status: StatusCode,
    raw_code: &str,
    obj: &Map<String, Value>,
) -> BitgetWireError {
    let code = sanitize_bitget_code(raw_code);
    let uncertain_http = matches!(status.as_u16(), 408 | 425);
    let kind = if uncertain_http {
        BitgetErrorKind::Unknown
    } else {
        classify_bitget_code(&code)
    };
    let msg = extract_message_string(obj).unwrap_or_default();
    let rate_limit = (kind == BitgetErrorKind::RateLimited).then(|| {
        Box::new(BitgetRateLimitInfo {
            http_status: status.as_u16(),
            code: Some(code.clone()),
            message: if msg.is_empty() {
                "rate_limit_exceeded".to_owned()
            } else {
                msg.clone()
            },
            retry_after_ms: None,
        })
    });
    let reason = if status == StatusCode::OK {
        format!("bitget_code_{code}_{}", kind.as_code_str())
    } else {
        format!(
            "bitget_http_{}_code_{code}_{}",
            status.as_u16(),
            kind.as_code_str()
        )
    };
    BitgetWireError {
        kind,
        code: Some(code),
        msg,
        http_status: status.as_u16(),
        rate_limit,
        reason,
    }
}

fn build_rate_limit_429_error(headers: &HeaderMap, raw_body: &[u8]) -> BitgetWireError {
    let retry_after_ms = parse_retry_after_ms(headers);
    let parsed_obj = parse_json_reject_duplicate_keys(raw_body)
        .ok()
        .and_then(|val| val.as_object().cloned());
    let (code, message) = match parsed_obj.as_ref() {
        Some(obj) => {
            let code = extract_code_string(obj).map(|c| sanitize_bitget_code(&c));
            let msg = extract_message_string(obj)
                .filter(|m| !m.is_empty())
                .unwrap_or_else(|| "Rate limit exceeded".to_owned());
            (code, msg)
        }
        None => {
            let raw_text = String::from_utf8_lossy(raw_body);
            let sanitized = sanitize_bitget_text(&raw_text, 160);
            let msg = if sanitized.is_empty() {
                "Rate limit exceeded".to_owned()
            } else {
                sanitized
            };
            (None, msg)
        }
    };
    let mut reason = match code.as_deref() {
        Some(c) => format!("bitget_http_429_code_{c}_rate_limited:{message}"),
        None => format!("bitget_http_429_rate_limited:{message}"),
    };
    if let Some(ra_ms) = retry_after_ms {
        reason.push_str(&format!(";retry_after_ms={ra_ms}"));
    }
    let info = BitgetRateLimitInfo {
        http_status: 429,
        code: code.clone(),
        message: message.clone(),
        retry_after_ms,
    };
    BitgetWireError {
        kind: BitgetErrorKind::RateLimited,
        code,
        msg: message,
        http_status: 429,
        rate_limit: Some(Box::new(info)),
        reason,
    }
}

fn parse_retry_after_ms(headers: &HeaderMap) -> Option<u64> {
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    if raw.is_empty() {
        return None;
    }
    let secs = parse_strict_decimal(raw)?;
    if secs < Decimal::ZERO {
        return None;
    }
    let millis = secs.checked_mul(Decimal::from(1000_u64))?.trunc();
    millis.to_u64()
}

fn extract_code_string(obj: &Map<String, Value>) -> Option<String> {
    let raw = obj.get("code").or_else(|| obj.get("ret_code"))?;
    match raw {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Value::Number(num) => num
            .as_i64()
            .map(|n| n.to_string())
            .or_else(|| num.as_u64().map(|n| n.to_string())),
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
    }
}

fn extract_message_string(obj: &Map<String, Value>) -> Option<String> {
    obj.get("msg")
        .or_else(|| obj.get("message"))
        .and_then(Value::as_str)
        .map(|s| sanitize_bitget_text(s, 160))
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

pub(crate) fn unknown_wire_error(http_status: u16, reason: String) -> BitgetWireError {
    BitgetWireError {
        kind: BitgetErrorKind::Unknown,
        code: None,
        msg: String::new(),
        http_status,
        rate_limit: None,
        reason,
    }
}
