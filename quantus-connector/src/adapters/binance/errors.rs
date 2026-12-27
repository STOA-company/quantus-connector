//! Binance REST error classification: strict `Unknown` vs sanitized definite 4xx `Rejected`.
use qb_http_client::StatusCode;
use serde_json::Value;

use crate::adapters::binance::json::parse_json_reject_duplicate_keys;

/// Classified Binance REST error category derived strictly from HTTP status and numeric `code`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinanceErrorKind {
    DuplicateOrder,
    InsufficientBalance,
    FilterFailure,
    InvalidOrder,
    OrderNotFound,
    AuthRejected,
    RateLimited,
    Uncertain,
    Unknown,
}

impl BinanceErrorKind {
    /// Returns a fixed, non-sensitive snake_case classifier token for ledger/audit recording.
    pub const fn as_code_str(self) -> &'static str {
        match self {
            Self::DuplicateOrder => "duplicate_order",
            Self::InsufficientBalance => "insufficient_balance",
            Self::FilterFailure => "filter_failure",
            Self::InvalidOrder => "invalid_order",
            Self::OrderNotFound => "order_not_found",
            Self::AuthRejected => "auth_rejected",
            Self::RateLimited => "rate_limited",
            Self::Uncertain => "uncertain",
            Self::Unknown => "unknown",
        }
    }
}

/// Sanitized Binance API or transport error (never retains raw upstream messages or secrets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BinanceWireError {
    pub(crate) kind: BinanceErrorKind,
    pub(crate) code: Option<i64>,
    pub(crate) reason: String,
}

pub(crate) fn extract_binance_error_code(value: &Value) -> Option<i64> {
    value
        .as_object()
        .and_then(|obj| obj.get("code"))
        .and_then(Value::as_i64)
        .filter(|code| *code < 0)
}

/// Classifies a negative Binance error code into a deterministic [`BinanceErrorKind`].
///
/// Raw upstream `msg` is inspected ONLY to distinguish Binance's shared `-2010` duplicate-order
/// response from insufficient-balance rejection, and is NEVER stored or surfaced.
pub(crate) fn classify_binance_error_code(
    status: StatusCode,
    code: i64,
    raw_msg: Option<&str>,
) -> BinanceErrorKind {
    if is_uncertain_http_status(status) {
        return if status == StatusCode::TOO_MANY_REQUESTS || status.as_u16() == 418 {
            BinanceErrorKind::RateLimited
        } else {
            BinanceErrorKind::Uncertain
        };
    }
    match code {
        -4116 => BinanceErrorKind::DuplicateOrder,
        -2010 => match raw_msg.map(str::to_ascii_lowercase) {
            Some(msg) if msg.contains("duplicate") => BinanceErrorKind::DuplicateOrder,
            Some(msg) if !msg.trim().is_empty() => BinanceErrorKind::InsufficientBalance,
            // Without a message a duplicate cannot be ruled out, so the order may already be live.
            Some(_) | None => BinanceErrorKind::Uncertain,
        },
        -2019 => BinanceErrorKind::InsufficientBalance,
        -1013 | -1111 | -4003 | -4014 | -4164 => BinanceErrorKind::FilterFailure,
        -1102 | -1104 | -1105 | -1116 | -1117 | -1121 | -2021 | -2022 | -4061 => {
            BinanceErrorKind::InvalidOrder
        }
        -2011 | -2013 => BinanceErrorKind::OrderNotFound,
        -1022 | -2014 | -2015 => BinanceErrorKind::AuthRejected,
        -1003 | -1015 => BinanceErrorKind::RateLimited,
        -1000 | -1001 | -1006 | -1007 | -1106 => BinanceErrorKind::Uncertain,
        _ => BinanceErrorKind::Unknown,
    }
}

/// Returns `true` ONLY for definite 4xx rejections (never 408/418/429/5xx, never duplicate/uncertain).
pub(crate) fn is_definite_write_rejection(status: StatusCode, kind: BinanceErrorKind) -> bool {
    if !status.is_client_error() || is_uncertain_http_status(status) {
        return false;
    }
    matches!(
        kind,
        BinanceErrorKind::FilterFailure
            | BinanceErrorKind::InsufficientBalance
            | BinanceErrorKind::InvalidOrder
            | BinanceErrorKind::OrderNotFound
            | BinanceErrorKind::AuthRejected
    )
}

/// Builds a sanitized rejection reason containing only numeric code and fixed category label.
pub(crate) fn sanitized_rejection_reason(code: i64, kind: BinanceErrorKind) -> String {
    format!("binance_code_{code}_{}", kind.as_code_str())
}

pub(crate) fn sanitize_binance_token(raw: &str) -> String {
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

/// Parses a Binance read response body (rejecting duplicate keys and negative error codes).
pub(crate) fn parse_binance_read_json(
    status: StatusCode,
    raw_body: &[u8],
) -> Result<Value, BinanceWireError> {
    if status != StatusCode::OK {
        return Err(classify_non_ok_response(status, raw_body));
    }
    let payload = parse_json_reject_duplicate_keys(raw_body)
        .map_err(|reason| unknown_wire_error(BinanceErrorKind::Unknown, None, reason))?;
    if let Some(code) = extract_binance_error_code(&payload) {
        let raw_msg = payload
            .as_object()
            .and_then(|obj| obj.get("msg"))
            .and_then(Value::as_str);
        let kind = classify_binance_error_code(status, code, raw_msg);
        return Err(unknown_wire_error(
            kind,
            Some(code),
            format!("binance_error_{code}_{}", kind.as_code_str()),
        ));
    }
    Ok(payload)
}

/// Classifies a non-200 HTTP response without ever exposing raw upstream error messages.
pub(crate) fn classify_non_ok_response(status: StatusCode, raw_body: &[u8]) -> BinanceWireError {
    if is_uncertain_http_status(status) {
        let kind = if status == StatusCode::TOO_MANY_REQUESTS || status.as_u16() == 418 {
            BinanceErrorKind::RateLimited
        } else {
            BinanceErrorKind::Uncertain
        };
        return unknown_wire_error(
            kind,
            None,
            format!("binance_http_status_{}", status.as_u16()),
        );
    }
    if let Ok(payload) = parse_json_reject_duplicate_keys(raw_body) {
        if let Some(code) = extract_binance_error_code(&payload) {
            let raw_msg = payload
                .as_object()
                .and_then(|obj| obj.get("msg"))
                .and_then(Value::as_str);
            let kind = classify_binance_error_code(status, code, raw_msg);
            let reason = format!(
                "binance_http_{}_code_{code}_{}",
                status.as_u16(),
                kind.as_code_str()
            );
            return unknown_wire_error(kind, Some(code), reason);
        }
    }
    unknown_wire_error(
        BinanceErrorKind::Unknown,
        None,
        format!("binance_http_status_{}", status.as_u16()),
    )
}

pub(crate) fn is_uncertain_http_status(status: StatusCode) -> bool {
    status.is_server_error()
        || status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.as_u16() == 418
}

pub(crate) fn unknown_wire_error(
    kind: BinanceErrorKind,
    code: Option<i64>,
    reason: String,
) -> BinanceWireError {
    BinanceWireError { kind, code, reason }
}
