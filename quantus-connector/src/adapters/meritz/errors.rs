//! Meritz body-first read response classification (zero raw vendor text exposure).
use qb_http_client::StatusCode;
use serde_json::{Map, Value};

/// Documented Meritz response codes representing success (`data` decides emptiness; `5820` only explains a missing `data`).
pub const MERITZ_SUCCESS_CODES: &[&str] = &["0000", "0001", "5620", "5762", "5766", "5820", "5822"];

/// Official `corrections.json`: KR quote APIs can answer HTTP 200 with healthy `data` and damaged `rsp_cd`.
pub const MERITZ_DATA_SUCCESS_PATHS: &[&str] = &["/market/v1/prices", "/market/v1/orderbook"];

/// Codes proving the gateway/business layer refused a request.
pub const MERITZ_GATEWAY_REFUSALS: &[&str] = &[
    "EGW00103", "EGW00202", "0760", "IGW50024", "IGW50004", "IGW50006", "IGW50002",
];

/// Gateway token refusal codes (`EGW00121`, `EGW00122`, `EGW00123`).
pub const MERITZ_TOKEN_REFUSALS: &[&str] = &["EGW00121", "EGW00122", "EGW00123"];

/// Gateway per-API rate limit code (`10/s` per path).
pub const MERITZ_RATE_LIMIT_CODE: &str = "EGW00200";

/// Gateway server-side error (`서버측 오류`): never coerced to success even with HTTP 200 + `data`.
pub const MERITZ_SERVER_ERROR_CODE: &str = "EGW00002";

/// Sanitizes a vendor code to strict ASCII `[A-Za-z0-9_-]{1,40}`, rejecting arbitrary vendor text.
pub fn meritz_sanitize_code(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 40
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

pub(super) fn is_four_digit_business_code(code: &str) -> bool {
    code.len() == 4 && code.bytes().all(|b| b.is_ascii_digit())
}

fn classify_exact_error_code(code: &str) -> Option<String> {
    if MERITZ_TOKEN_REFUSALS.contains(&code) {
        return Some(format!("meritz_token_refused_{code}"));
    }
    if code == MERITZ_RATE_LIMIT_CODE {
        return Some(format!("meritz_rate_limited_{MERITZ_RATE_LIMIT_CODE}"));
    }
    if code == MERITZ_SERVER_ERROR_CODE {
        return Some(format!("meritz_server_error_{MERITZ_SERVER_ERROR_CODE}"));
    }
    if MERITZ_GATEWAY_REFUSALS.contains(&code)
        || (is_four_digit_business_code(code) && !MERITZ_SUCCESS_CODES.contains(&code))
    {
        return match meritz_sanitize_code(code) {
            Some(clean) => Some(format!("meritz_rejected_{clean}")),
            None => Some("meritz_rejected_unknown_code".to_owned()),
        };
    }
    None
}

fn classify_error_candidates(raw: &str) -> Option<String> {
    let leading: String = raw
        .chars()
        .skip_while(|ch| ch.is_control() || ch.is_whitespace())
        .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
        .collect::<String>()
        .to_ascii_uppercase();
    let first_token: String = raw
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>()
        .to_ascii_uppercase();
    let stripped: String = raw
        .chars()
        .filter(|ch| !ch.is_control() && !ch.is_whitespace())
        .collect::<String>()
        .to_ascii_uppercase();
    let candidates = [leading.as_str(), first_token.as_str(), stripped.as_str()];
    for code in candidates {
        if !code.is_empty() {
            if let Some(err) = classify_exact_error_code(code) {
                return Some(err);
            }
        }
    }
    for code in candidates {
        if code.starts_with("EGW") || code.starts_with("IGW") {
            return match meritz_sanitize_code(code) {
                Some(clean) => Some(format!("meritz_rejected_{clean}")),
                None => Some("meritz_rejected_unknown_code".to_owned()),
            };
        }
    }
    None
}

/// Body-first judgement for a Meritz read GET response (HTTP 500 JSON errors parsed before status).
///
/// Explicit error codes (`EGW00002`, gateway/token/rate-limit refusals, clean 4-digit business
/// refusals, `EGW`/`IGW` codes) and ANY `rsp_cd` containing ASCII control characters (including
/// NUL `\0`) are rejected BEFORE `MERITZ_DATA_SUCCESS_PATHS` correction, so HTTP 200 with
/// non-empty `data` and a control-corrupted or error `rsp_cd` can never coerce to success.
pub(crate) fn classify_meritz_read(
    status: StatusCode,
    path: &str,
    obj: &Map<String, Value>,
) -> Result<(), String> {
    let Some(rsp_cd) = obj.get("rsp_cd").and_then(Value::as_str) else {
        return Err("meritz_missing_rsp_cd".to_owned());
    };
    if MERITZ_SUCCESS_CODES.contains(&rsp_cd) {
        if status != StatusCode::OK {
            return Err(format!("meritz_unexpected_http_status_{}", status.as_u16()));
        }
        return Ok(());
    }
    if let Some(err) = classify_error_candidates(rsp_cd) {
        return Err(err);
    }
    if rsp_cd.chars().any(char::is_control) {
        return Err("meritz_corrupted_rsp_cd".to_owned());
    }
    let data = obj.get("data");
    if status == StatusCode::OK
        && MERITZ_DATA_SUCCESS_PATHS.contains(&path)
        && data
            .and_then(Value::as_object)
            .is_some_and(|m| !m.is_empty())
    {
        return Ok(());
    }
    match meritz_sanitize_code(rsp_cd.trim()) {
        Some(code) => Err(format!("meritz_rejected_{code}")),
        None => Err("meritz_rejected_unknown_code".to_owned()),
    }
}
