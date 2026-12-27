//! Korbit v2 `{success, data, error}` envelope unwrapping and symbolic error classification.
//!
//! Matches the reference client: catches `success == false` on BOTH HTTP 200 and >= 400,
//! reads symbolic codes from `error.message` (since `error.code` merely repeats the HTTP status),
//! and preserves HTTP 429 body & `Retry-After`.
use qb_http_client::{header::HeaderMap, StatusCode};

use crate::adapters::krw_common::{
    errors::{map_http_429, sanitize_code, sanitize_text, KrwErrorKind, KrwWireError},
    json::{parse_strict_krw_json, KrwJson},
    KrwVenue,
};

const MAX_MSG_LEN: usize = 160;

const ORDER_NOT_FOUND_MESSAGES: &[&str] = &[
    "ORDER_NOT_FOUND",
    "ORDER_ALREADY_CANCELED",
    "ORDER_ALREADY_EXPIRED",
    "ORDER_ALREADY_FILLED",
];

/// Unwraps Korbit's `{"success": true/false, "data": ...}` response envelope.
pub(crate) fn unwrap_korbit_envelope(
    status: StatusCode,
    headers: &HeaderMap,
    raw_body: &[u8],
    accept_created: bool,
) -> Result<KrwJson, Box<KrwWireError>> {
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Err(Box::new(map_http_429(KrwVenue::Korbit, headers, raw_body)));
    }
    if status.is_server_error() {
        return Err(Box::new(KrwWireError::unknown(
            KrwVenue::Korbit,
            Some(status.as_u16()),
            format!("korbit_http_status_{}", status.as_u16()),
        )));
    }
    let payload = parse_strict_krw_json(raw_body).map_err(|reason| {
        Box::new(KrwWireError::unknown(
            KrwVenue::Korbit,
            Some(status.as_u16()),
            if status.is_success() {
                format!("korbit_{reason}")
            } else {
                format!("korbit_http_status_{}", status.as_u16())
            },
        ))
    })?;
    if payload.get("success").and_then(KrwJson::as_bool) == Some(false) {
        return Err(Box::new(map_korbit_error(status, &payload)));
    }
    let ok_status = status == StatusCode::OK || (accept_created && status == StatusCode::CREATED);
    if !ok_status {
        if payload.get("error").is_some()
            || status == StatusCode::UNAUTHORIZED
            || status == StatusCode::FORBIDDEN
        {
            return Err(Box::new(map_korbit_error(status, &payload)));
        }
        return Err(Box::new(KrwWireError::unknown(
            KrwVenue::Korbit,
            Some(status.as_u16()),
            format!("korbit_http_status_{}", status.as_u16()),
        )));
    }
    if let Some(data) = payload.get("data") {
        Ok(data.clone())
    } else if payload.get("success").and_then(KrwJson::as_bool) == Some(true) {
        Ok(KrwJson::Null)
    } else {
        Ok(payload)
    }
}

fn map_korbit_error(status: StatusCode, payload: &KrwJson) -> KrwWireError {
    let err_obj = payload.get("error").and_then(KrwJson::as_object);
    let inner_code = err_obj
        .and_then(|o| o.get("code"))
        .and_then(KrwJson::as_i64)
        .and_then(|c| u16::try_from(c).ok());
    let effective_status = if status == StatusCode::OK {
        inner_code.unwrap_or(status.as_u16())
    } else {
        status.as_u16()
    };
    let raw_msg = err_obj
        .and_then(|o| o.get("message"))
        .and_then(KrwJson::as_str)
        .unwrap_or("");
    let message = sanitize_text(raw_msg, MAX_MSG_LEN);
    let kind = if effective_status == 401 || effective_status == 403 {
        KrwErrorKind::Authentication
    } else {
        classify_korbit_message(raw_msg)
    };
    let display_msg = if message.is_empty() {
        if kind == KrwErrorKind::Authentication {
            "unauthorized".to_owned()
        } else {
            "unknown error".to_owned()
        }
    } else {
        message
    };
    let code = if raw_msg.is_empty() {
        None
    } else {
        Some(sanitize_code(raw_msg))
    };
    let code_tag = code.as_deref().unwrap_or("none");
    let reason = format!(
        "korbit_http_{effective_status}_{}_{code_tag}",
        kind.as_code_str()
    );
    KrwWireError {
        exchange: KrwVenue::Korbit,
        status: Some(effective_status),
        kind,
        code,
        message: display_msg,
        raw_body: None,
        retry_after_secs: None,
        reason,
    }
}

fn classify_korbit_message(msg: &str) -> KrwErrorKind {
    if msg == "NO_BALANCE" {
        return KrwErrorKind::InsufficientBalance;
    }
    if ORDER_NOT_FOUND_MESSAGES.contains(&msg) {
        return KrwErrorKind::OrderNotFound;
    }
    if msg == "DUPLICATE_CLIENT_ORDER_ID" {
        return KrwErrorKind::DuplicateOrder;
    }
    if msg == "EXCEED_TIME_WINDOW" {
        return KrwErrorKind::Authentication;
    }
    if msg == "INVALID_CURRENCY_PAIR" {
        return KrwErrorKind::SymbolNotFound;
    }
    KrwErrorKind::Exchange
}
