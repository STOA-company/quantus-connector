//! Toss Securities HTTP error classification, error code sanitization, and envelope unwrapping.
use qb_http_client::StatusCode;
use serde_json::Value;

use crate::adapters::toss::json::parse_json_reject_duplicate_keys;

/// Classified outcome of a non-2xx Toss write HTTP response (never contains raw vendor messages).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TossWriteHttpError {
    /// Definite 4xx rejection carrying only an allowlist-sanitized error code (or `None`).
    Rejected {
        status_code: u16,
        code: Option<String>,
    },
    /// Uncertain outcome (`408`, `409 request-in-progress`, `idempotency-key-conflict`, `5xx`, etc.).
    Unknown { reason: String },
}

/// Validates a Toss vendor error code against `[A-Za-z0-9_-]{1,40}`, returning `None` outside it.
pub fn toss_sanitize_error_code(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.len() > 40 {
        return None;
    }
    if raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        Some(raw.to_owned())
    } else {
        None
    }
}

/// Classifies a non-2xx Toss write HTTP response without ever exposing raw vendor `message` text.
///
/// - `408`, `(409 && code == "request-in-progress")`, `code == "idempotency-key-conflict"`,
///   `5xx`, or unparseable 4xx bodies -> [`TossWriteHttpError::Unknown`]
/// - Other valid-JSON `4xx` -> [`TossWriteHttpError::Rejected`] with sanitized code (`[A-Za-z0-9_-]{1,40}` or `None`)
pub fn classify_toss_write_http_error(status: StatusCode, raw_body: &[u8]) -> TossWriteHttpError {
    let code_num = status.as_u16();
    if status == StatusCode::REQUEST_TIMEOUT {
        return TossWriteHttpError::Unknown {
            reason: "toss_http_408_timeout".to_owned(),
        };
    }
    if status.is_server_error() || !status.is_client_error() {
        return TossWriteHttpError::Unknown {
            reason: format!("toss_http_status_{code_num}"),
        };
    }
    let Ok(parsed) = parse_json_reject_duplicate_keys(raw_body) else {
        return TossWriteHttpError::Unknown {
            reason: format!("toss_http_{code_num}_unparseable_error"),
        };
    };
    let raw_code = extract_raw_error_code(&parsed);
    if status == StatusCode::CONFLICT && raw_code == Some("request-in-progress") {
        return TossWriteHttpError::Unknown {
            reason: "toss_request_in_progress".to_owned(),
        };
    }
    if raw_code == Some("idempotency-key-conflict") {
        return TossWriteHttpError::Unknown {
            reason: "toss_idempotency_key_conflict".to_owned(),
        };
    }
    let sanitized = raw_code.and_then(toss_sanitize_error_code);
    TossWriteHttpError::Rejected {
        status_code: code_num,
        code: sanitized,
    }
}

/// Parses a Toss HTTP 200 (or allowed 201 for writes) response, rejecting duplicate JSON keys
/// and unwrapping the Toss OpenAPI `{"result": ...}` envelope if present.
pub(crate) fn unwrap_toss_ok_result(
    status: StatusCode,
    raw_body: &[u8],
    allow_created: bool,
) -> Result<Value, String> {
    let ok_status = status == StatusCode::OK || (allow_created && status == StatusCode::CREATED);
    if !ok_status {
        return Err(format!("toss_http_status_{}", status.as_u16()));
    }
    let mut parsed = parse_json_reject_duplicate_keys(raw_body)?;
    let Some(obj) = parsed.as_object_mut() else {
        return Ok(parsed);
    };
    let has_error = obj.get("error").is_some_and(|val| !val.is_null());
    if has_error {
        return Err("toss_ok_status_with_error_body".to_owned());
    }
    if let Some(result) = obj.remove("result") {
        return Ok(result);
    }
    Ok(parsed)
}

fn extract_raw_error_code(value: &Value) -> Option<&str> {
    let obj = value.as_object()?;
    if let Some(err_obj) = obj.get("error").and_then(Value::as_object) {
        return err_obj.get("code").and_then(Value::as_str);
    }
    obj.get("code").and_then(Value::as_str)
}
