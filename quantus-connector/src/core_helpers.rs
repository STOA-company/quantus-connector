//! Shared internal validation, decimal parsing, and bounded HTTP body helpers for `core`.
use qb_http_client::{NoRetry, Response};
use rust_decimal::Decimal;

use crate::core::ConnectorError;

pub(crate) fn is_clean_text(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.trim() == value
        && !value.bytes().any(|b| b < 0x20 || b == 0x7f)
}

pub(crate) fn is_safe_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

pub(crate) fn normalize_origin(
    base_url: &str,
    sample_target: &str,
) -> Result<String, ConnectorError> {
    let trimmed = base_url.strip_suffix('/').unwrap_or(base_url);
    if trimmed.is_empty() || !NoRetry::preserves_target(trimmed, sample_target) {
        return Err(ConnectorError::invalid_config("invalid_base_url_origin"));
    }
    Ok(trimmed.to_owned())
}

pub(crate) fn parse_strict_decimal(text: &str) -> Option<Decimal> {
    if text.is_empty() {
        return None;
    }
    let unsigned = text.strip_prefix('-').unwrap_or(text);
    let mut parts = unsigned.split('.');
    let whole = parts.next()?;
    let fraction = parts.next();
    if whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || fraction.is_some_and(|frac| frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()))
        || parts.next().is_some()
    {
        return None;
    }
    Decimal::from_str_exact(text).ok()
}

pub(crate) async fn read_body_bounded(
    response: &mut Response,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let next_len = body
                    .len()
                    .checked_add(chunk.len())
                    .ok_or_else(|| "response_body_overflow".to_owned())?;
                if next_len > limit {
                    return Err("response_body_too_large".to_owned());
                }
                body.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(body),
            Err(error) => return Err(classify_http_error(error)),
        }
    }
}

pub(crate) fn classify_http_error(error: qb_http_client::Error) -> String {
    match error {
        qb_http_client::Error::Deadline => "http_deadline_exceeded".to_owned(),
        qb_http_client::Error::Transport => "http_transport_error".to_owned(),
        qb_http_client::Error::Client => "http_client_error".to_owned(),
    }
}
