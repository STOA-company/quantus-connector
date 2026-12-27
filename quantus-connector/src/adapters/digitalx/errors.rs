//! DigitalX Open API v2 envelope unwrapping and conservative error classification.
use qb_http_client::StatusCode;
use serde_json::Value;

use crate::adapters::digitalx::json::{parse_strict_json, StrictJsonError};

/// Definitive placement rejection codes.
pub(crate) const DIGITALX_REJECT_CODES: [&str; 10] = [
    "BAD_REQUEST",
    "INVALID_CURRENCY_PAIR",
    "INVALID_USER_STATUS",
    "ONLY_SELL_LIMIT_ORDERS_ALLOWED",
    "ORDER_VALUE_TOO_LARGE",
    "ORDER_VALUE_TOO_SMALL",
    "PRICE_OVER_UPPER_BOUND",
    "PRICE_UNDER_LOWER_BOUND",
    "PRICE_TICK_SIZE_INVALID",
    "TOO_MANY_OPEN_ORDERS",
];

/// Authentication rejection codes (includes sandbox HTTP 400 codes).
pub(crate) const DIGITALX_AUTH_CODES: [&str; 6] = [
    "EXCEED_TIME_WINDOW",
    "KEY_NOT_FOUND",
    "KEY_EXPIRED",
    "KEY_DEACTIVATED",
    "SIGNATURE_NOT_MATCH",
    "NO_SUBMIT_KEY_OR_SIGNATURE",
];

const ORDER_NOT_FOUND_CODES: [&str; 4] = [
    "ORDER_NOT_FOUND",
    "ORDER_ALREADY_CANCELED",
    "ORDER_ALREADY_EXPIRED",
    "ORDER_ALREADY_FILLED",
];

/// Classified DigitalX Open API v2 error family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigitalXErrorKind {
    Authentication,
    RateLimited,
    /// `DUPLICATE_CLIENT_ORDER_ID` — must reconcile before assuming rejected.
    DuplicateOrder,
    InsufficientBalance,
    InvalidOrder,
    OrderNotFound,
    /// 5xx, timeout, malformed envelope, or unlisted error code — never a definitive rejection.
    Unknown,
}

impl DigitalXErrorKind {
    pub(crate) fn as_label(self) -> &'static str {
        match self {
            Self::Authentication => "authentication",
            Self::RateLimited => "rate_limited",
            Self::DuplicateOrder => "duplicate_order",
            Self::InsufficientBalance => "insufficient_balance",
            Self::InvalidOrder => "invalid_order",
            Self::OrderNotFound => "order_not_found",
            Self::Unknown => "unknown",
        }
    }
}

/// Sanitized DigitalX wire error exposing only uppercase symbolic codes (never signed echoes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigitalXWireError {
    pub kind: DigitalXErrorKind,
    pub http_status: u16,
    pub code: String,
    pub retry_after: Option<String>,
    pub reason: String,
}

pub(crate) fn sanitize_symbolic_code(raw: &str) -> String {
    if !raw.is_empty()
        && raw.len() <= 64
        && raw
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        raw.to_owned()
    } else {
        "UNKNOWN".to_owned()
    }
}

pub(crate) fn sanitize_retry_after(raw: Option<&str>) -> Option<String> {
    let text = raw?.trim();
    if !text.is_empty() && text.len() <= 32 && text.bytes().all(|b| b.is_ascii_digit()) {
        Some(text.to_owned())
    } else {
        None
    }
}

/// Maps HTTP/envelope status + symbolic message following the reference client.
pub(crate) fn map_digitalx_error(
    effective_status: u16,
    raw_code: &str,
    retry_after: Option<String>,
) -> DigitalXWireError {
    let safe_code = sanitize_symbolic_code(raw_code);
    let kind = if effective_status >= 500 {
        DigitalXErrorKind::Unknown
    } else if effective_status == 429 {
        DigitalXErrorKind::RateLimited
    } else if effective_status == 401
        || effective_status == 403
        || DIGITALX_AUTH_CODES.contains(&safe_code.as_str())
    {
        DigitalXErrorKind::Authentication
    } else if safe_code == "DUPLICATE_CLIENT_ORDER_ID" {
        DigitalXErrorKind::DuplicateOrder
    } else if safe_code == "NO_BALANCE" {
        DigitalXErrorKind::InsufficientBalance
    } else if DIGITALX_REJECT_CODES.contains(&safe_code.as_str()) {
        DigitalXErrorKind::InvalidOrder
    } else if ORDER_NOT_FOUND_CODES.contains(&safe_code.as_str()) {
        DigitalXErrorKind::OrderNotFound
    } else {
        DigitalXErrorKind::Unknown
    };
    let code = if kind == DigitalXErrorKind::Authentication {
        "AUTH_REJECTED".to_owned()
    } else {
        safe_code
    };
    let reason = format!(
        "digitalx_http_{effective_status}_{}_{code}",
        kind.as_label()
    );
    DigitalXWireError {
        kind,
        http_status: effective_status,
        code,
        retry_after,
        reason,
    }
}

/// Unwraps `{"success": true, "data": ...}` and handles HTTP 200 `success: false` envelopes.
pub(crate) fn unwrap_digitalx_envelope(
    status: StatusCode,
    raw_body: &[u8],
    retry_after: Option<String>,
) -> Result<Value, DigitalXWireError> {
    let code_u16 = status.as_u16();
    if status.is_server_error() {
        return Err(unknown_error(
            code_u16,
            retry_after,
            format!("digitalx_http_status_{code_u16}"),
        ));
    }
    let payload = match parse_strict_json(raw_body) {
        Ok(val) => val,
        Err(StrictJsonError::DuplicateKey) => {
            return Err(unknown_error(
                code_u16,
                retry_after,
                "digitalx_duplicate_json_key".to_owned(),
            ));
        }
        Err(StrictJsonError::InvalidJson) => {
            return Err(fallback_status_error(
                code_u16,
                retry_after,
                "digitalx_invalid_json",
            ));
        }
    };
    let Some(obj) = payload.as_object() else {
        return Err(unknown_error(
            code_u16,
            retry_after,
            "digitalx_malformed_response".to_owned(),
        ));
    };
    match obj.get("success").and_then(Value::as_bool) {
        Some(true) if status.is_success() => Ok(obj.get("data").cloned().unwrap_or(Value::Null)),
        Some(false) => {
            let err_obj = obj.get("error").and_then(Value::as_object);
            let effective = if code_u16 >= 400 {
                code_u16
            } else if let Some(parsed) = parse_error_status(err_obj.and_then(|e| e.get("code"))) {
                parsed
            } else {
                return Err(unknown_error(
                    code_u16,
                    retry_after,
                    "digitalx_malformed_error_response".to_owned(),
                ));
            };
            let msg = err_obj
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("");
            Err(map_digitalx_error(effective, msg, retry_after))
        }
        Some(true) | None => Err(fallback_status_error(
            code_u16,
            retry_after,
            "digitalx_malformed_response",
        )),
    }
}

fn fallback_status_error(
    code_u16: u16,
    retry_after: Option<String>,
    fallback_reason: &str,
) -> DigitalXWireError {
    if matches!(code_u16, 401 | 403 | 429) {
        map_digitalx_error(code_u16, "", retry_after)
    } else {
        unknown_error(code_u16, retry_after, fallback_reason.to_owned())
    }
}

fn parse_error_status(raw: Option<&Value>) -> Option<u16> {
    match raw {
        None => Some(200),
        Some(Value::Number(num)) => num.as_u64().and_then(|v| u16::try_from(v).ok()),
        Some(Value::String(s)) => s.trim().parse::<u16>().ok(),
        Some(Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_)) => None,
    }
}

pub(crate) fn unknown_error(
    http_status: u16,
    retry_after: Option<String>,
    reason: String,
) -> DigitalXWireError {
    DigitalXWireError {
        kind: DigitalXErrorKind::Unknown,
        http_status,
        code: "UNKNOWN".to_owned(),
        retry_after,
        reason,
    }
}
