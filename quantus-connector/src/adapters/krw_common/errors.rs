//! Unified error classification for KRW spot adapters (Upbit, Bithumb, Korbit).
//!
//! Preserves symbolic `error.name` on `Authentication` (e.g. Upbit `no_authorization_ip`),
//! handles HTTP 200 error envelopes (both Upbit/Bithumb and Korbit), preserves HTTP 429 response
//! bodies & `Retry-After` headers, and keeps ambiguous/5xx/network errors `Unknown`.
use qb_http_client::{header::HeaderMap, StatusCode};
use rust_decimal::Decimal;

use crate::adapters::krw_common::{
    json::{parse_strict_krw_json, parse_wire_decimal, KrwJson},
    redact::{is_symbolic_code, looks_like_credential, redact_credentials},
    KrwVenue,
};

const MAX_MESSAGE_LEN: usize = 160;
const MAX_RAW_429_LEN: usize = 256;
const MAX_CODE_LEN: usize = 64;

/// Deterministic error category mapped from venue error envelopes or transport/HTTP status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KrwErrorKind {
    Authentication,
    InsufficientBalance,
    OrderNotFound,
    DuplicateOrder,
    RateLimited,
    SymbolNotFound,
    InvalidOrder,
    Exchange,
    Unknown,
}

impl KrwErrorKind {
    pub const fn as_code_str(self) -> &'static str {
        match self {
            Self::Authentication => "auth",
            Self::InsufficientBalance => "insufficient_balance",
            Self::OrderNotFound => "order_not_found",
            Self::DuplicateOrder => "duplicate_order",
            Self::RateLimited => "rate_limited",
            Self::SymbolNotFound => "symbol_not_found",
            Self::InvalidOrder => "invalid_order",
            Self::Exchange => "exchange_error",
            Self::Unknown => "unknown",
        }
    }

    /// True ONLY for definitive exchange-confirmed pre-execution rejections on order submission.
    ///
    /// `DuplicateOrder`, `RateLimited`, unclassified `Exchange`, and `Unknown` NEVER return `true`
    /// so ambiguous orders stay `Unknown` in the ledger and trigger read reconciliation.
    pub const fn is_definitive_order_reject(self) -> bool {
        matches!(
            self,
            Self::Authentication
                | Self::InsufficientBalance
                | Self::OrderNotFound
                | Self::SymbolNotFound
                | Self::InvalidOrder
        )
    }
}

/// Venue-specific symbolic `error.name` classification table for KRW-v1 envelopes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct KrwV1ErrorPolicy {
    pub(crate) venue: KrwVenue,
    pub(crate) auth_names: &'static [&'static str],
    pub(crate) rate_limit_names: &'static [&'static str],
    pub(crate) duplicate_order_names: &'static [&'static str],
}

/// Structured, control-character-sanitized wire error (never contains credentials/tokens).
#[derive(Clone, PartialEq, Eq)]
pub struct KrwWireError {
    pub exchange: KrwVenue,
    pub status: Option<u16>,
    pub kind: KrwErrorKind,
    pub code: Option<String>,
    pub message: String,
    pub raw_body: Option<String>,
    pub retry_after_secs: Option<Decimal>,
    pub reason: String,
}

impl std::fmt::Debug for KrwWireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KrwWireError")
            .field("exchange", &self.exchange)
            .field("status", &self.status)
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl KrwWireError {
    pub(crate) fn unknown(exchange: KrwVenue, status: Option<u16>, reason: String) -> Self {
        Self {
            exchange,
            status,
            kind: KrwErrorKind::Unknown,
            code: None,
            message: String::new(),
            raw_body: None,
            retry_after_secs: None,
            reason,
        }
    }
}

/// Strips control characters, redacts credential-shaped tokens, and trims text to at most `max_len` Unicode scalar values.
pub(crate) fn sanitize_text(raw: &str, max_len: usize) -> String {
    let printable: String = raw.chars().filter(|ch| !ch.is_control()).collect();
    redact_credentials(&printable)
        .chars()
        .take(max_len)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Restricts symbolic error codes to safe identifier characters (`A-Z a-z 0-9 _ - .`).
pub(crate) fn sanitize_code(raw: &str) -> String {
    let clean: String = raw
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
        .collect();
    if clean.is_empty() || (looks_like_credential(&clean) && !is_symbolic_code(&clean)) {
        "unknown".to_owned()
    } else {
        clean.chars().take(MAX_CODE_LEN).collect()
    }
}

/// Parses an HTTP `Retry-After` numeric delay header into exact `Decimal` seconds.
pub(crate) fn parse_retry_after(headers: &HeaderMap) -> Option<Decimal> {
    let val = headers.get("retry-after")?.to_str().ok()?.trim();
    if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    parse_wire_decimal(val).filter(|d| !d.is_sign_negative())
}

/// Maps HTTP 429 while preserving the sanitized response body, symbolic venue code, message,
/// and `Retry-After` header.
pub(crate) fn map_http_429(venue: KrwVenue, headers: &HeaderMap, raw_body: &[u8]) -> KrwWireError {
    let retry_after_secs = parse_retry_after(headers);
    let raw_snippet = if venue == KrwVenue::Upbit {
        String::new()
    } else {
        sanitize_text(&String::from_utf8_lossy(raw_body), MAX_RAW_429_LEN)
    };
    let (code, message) = extract_429_code_message(raw_body);
    let (code, message) = if venue == KrwVenue::Upbit {
        (code.filter(|s| s == "too_many_requests"), String::new())
    } else {
        (code, message)
    };
    let code_tag = code.as_deref().unwrap_or("http_429");
    let reason = format!(
        "{}_http_429_rate_limited_{}",
        venue.as_wire_str(),
        sanitize_code(code_tag)
    );
    KrwWireError {
        exchange: venue,
        status: Some(StatusCode::TOO_MANY_REQUESTS.as_u16()),
        kind: KrwErrorKind::RateLimited,
        code,
        message: if message.is_empty() {
            "Rate limit exceeded".to_owned()
        } else {
            message
        },
        raw_body: (!raw_snippet.is_empty()).then_some(raw_snippet),
        retry_after_secs,
        reason,
    }
}

fn extract_429_code_message(raw_body: &[u8]) -> (Option<String>, String) {
    let Ok(parsed) = parse_strict_krw_json(raw_body) else {
        let text = sanitize_text(&String::from_utf8_lossy(raw_body), MAX_MESSAGE_LEN);
        return (None, text);
    };
    if let Some(err_obj) = parsed.get("error").and_then(KrwJson::as_object) {
        let name = err_obj
            .get("name")
            .and_then(KrwJson::as_scalar_str)
            .map(sanitize_code);
        let msg = err_obj
            .get("message")
            .and_then(KrwJson::as_str)
            .map(|s| sanitize_text(s, MAX_MESSAGE_LEN))
            .unwrap_or_default();
        let code = name.or_else(|| {
            err_obj
                .get("code")
                .and_then(KrwJson::as_scalar_str)
                .map(sanitize_code)
        });
        return (code, msg);
    }
    let code = parsed
        .get("code")
        .and_then(KrwJson::as_scalar_str)
        .map(sanitize_code);
    let msg = parsed
        .get("message")
        .or_else(|| parsed.get("msg"))
        .and_then(KrwJson::as_str)
        .map(|s| sanitize_text(s, MAX_MESSAGE_LEN))
        .unwrap_or_default();
    (code, msg)
}

/// Shared `{"error": {"name": <str|int>, "message": <str>}}` mapper for Upbit and Bithumb.
///
/// Invoked on BOTH HTTP 200 and HTTP >= 400 so HTTP 200 error envelopes (e.g. Bithumb returning
/// `HTTP 200 {"error":{"name":404,"message":"Code not found"}}`) are always caught.
pub(crate) fn map_krw_v1_error(
    policy: KrwV1ErrorPolicy,
    status: StatusCode,
    payload: &KrwJson,
) -> Option<KrwWireError> {
    let venue = policy.venue;
    let raw_err = payload.get("error")?;
    let Some(err_obj) = raw_err.as_object() else {
        let msg = raw_err
            .as_scalar_str()
            .map(|s| sanitize_text(s, MAX_MESSAGE_LEN))
            .unwrap_or_else(|| "Unknown error".to_owned());
        return Some(KrwWireError {
            exchange: venue,
            status: Some(status.as_u16()),
            kind: KrwErrorKind::Exchange,
            code: None,
            message: if venue == KrwVenue::Upbit {
                "exchange_error".to_owned()
            } else {
                msg
            },
            raw_body: None,
            retry_after_secs: None,
            reason: format!(
                "{}_http_{}_exchange_error",
                venue.as_wire_str(),
                status.as_u16()
            ),
        });
    };
    let name_raw = err_obj
        .get("name")
        .and_then(KrwJson::as_scalar_str)
        .unwrap_or("");
    let message = err_obj
        .get("message")
        .and_then(KrwJson::as_str)
        .map(|s| sanitize_text(s, MAX_MESSAGE_LEN))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Unknown error".to_owned());
    // An error envelope without a name is still an error, never a successful payload.
    let kind = match classify_v1_name(name_raw, policy) {
        Some(kind) => kind,
        None if status.is_success() => KrwErrorKind::Exchange,
        None => return None,
    };
    let clean_name = sanitize_code(name_raw);
    let (clean_name, message) = if venue == KrwVenue::Upbit {
        let safe = safe_upbit_code(name_raw);
        (safe, kind.as_code_str().to_owned())
    } else {
        (clean_name, message)
    };
    let reason = format!(
        "{}_http_{}_{}_{}",
        venue.as_wire_str(),
        status.as_u16(),
        kind.as_code_str(),
        clean_name
    );
    Some(KrwWireError {
        exchange: venue,
        status: Some(status.as_u16()),
        kind,
        code: Some(clean_name),
        message,
        raw_body: None,
        retry_after_secs: None,
        reason,
    })
}

fn safe_upbit_code(name_raw: &str) -> String {
    match name_raw {
        "invalid_query_payload"
        | "jwt_verification"
        | "invalid_jwt"
        | "expired_access_key"
        | "no_authorization_ip"
        | "too_many_requests"
        | "duplicated_identifier"
        | "order_not_found"
        | "under_min_total_bid"
        | "under_min_total_ask"
        | "invalid_price_bid"
        | "invalid_price_ask"
        | "insufficient_funds_bid"
        | "insufficient_funds_ask"
        | "validation_error"
        | "out_of_scope"
        | "nonce_used"
        | "create_bid_error"
        | "create_ask_error"
        | "404" => name_raw.to_owned(),
        _ => "unknown".to_owned(),
    }
}

fn classify_v1_name(name: &str, policy: KrwV1ErrorPolicy) -> Option<KrwErrorKind> {
    if name == "404" {
        return Some(KrwErrorKind::SymbolNotFound);
    }
    if name.contains("insufficient_funds") {
        return Some(KrwErrorKind::InsufficientBalance);
    }
    if policy.auth_names.contains(&name) {
        return Some(KrwErrorKind::Authentication);
    }
    if name == "order_not_found" {
        return Some(KrwErrorKind::OrderNotFound);
    }
    if policy.duplicate_order_names.contains(&name) {
        return Some(KrwErrorKind::DuplicateOrder);
    }
    if policy.rate_limit_names.contains(&name) {
        return Some(KrwErrorKind::RateLimited);
    }
    if !name.is_empty() {
        return Some(KrwErrorKind::Exchange);
    }
    None
}

/// Unwraps a KRW-v1 (Upbit/Bithumb) raw HTTP response into [`KrwJson`], checking 5xx, 429 body
/// preservation, duplicate JSON keys, HTTP 200 error envelopes, and non-2xx error bodies.
pub(crate) fn unwrap_krw_v1_response(
    policy: KrwV1ErrorPolicy,
    status: StatusCode,
    headers: &HeaderMap,
    raw_body: &[u8],
    accept_created: bool,
) -> Result<KrwJson, Box<KrwWireError>> {
    let venue = policy.venue;
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Err(Box::new(map_http_429(venue, headers, raw_body)));
    }
    if status.is_server_error() {
        return Err(Box::new(KrwWireError::unknown(
            venue,
            Some(status.as_u16()),
            format!("{}_http_status_{}", venue.as_wire_str(), status.as_u16()),
        )));
    }
    let payload = parse_strict_krw_json(raw_body).map_err(|reason| {
        Box::new(KrwWireError::unknown(
            venue,
            Some(status.as_u16()),
            if status.is_success() {
                format!("{}_{reason}", venue.as_wire_str())
            } else {
                format!("{}_http_status_{}", venue.as_wire_str(), status.as_u16())
            },
        ))
    })?;
    if let Some(mapped) = map_krw_v1_error(policy, status, &payload) {
        return Err(Box::new(mapped));
    }
    let ok_status = status == StatusCode::OK || (accept_created && status == StatusCode::CREATED);
    if !ok_status {
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            return Err(Box::new(KrwWireError {
                exchange: venue,
                status: Some(status.as_u16()),
                kind: KrwErrorKind::Authentication,
                code: None,
                message: "unauthorized".to_owned(),
                raw_body: None,
                retry_after_secs: None,
                reason: format!("{}_http_{}_auth", venue.as_wire_str(), status.as_u16()),
            }));
        }
        return Err(Box::new(KrwWireError::unknown(
            venue,
            Some(status.as_u16()),
            format!("{}_http_status_{}", venue.as_wire_str(), status.as_u16()),
        )));
    }
    Ok(payload)
}
