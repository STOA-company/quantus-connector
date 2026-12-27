//! Binance HMAC-SHA256 query-string signing, `X-MBX-APIKEY` header construction, and redacted credentials.
use std::fmt;

use hmac::{Hmac, Mac};
use qb_http_client::header::{HeaderMap, HeaderName, HeaderValue};
use qb_types::{time::UtcInstant, Secret};
use sha2::Sha256;

use crate::{adapters::binance::env::MAX_BINANCE_RECV_WINDOW_MS, core::ConnectorError};

type HmacSha256 = Hmac<Sha256>;

pub(crate) const API_KEY_HEADER: HeaderName = HeaderName::from_static("x-mbx-apikey");

/// Redacted API credentials for signed Binance REST endpoints.
pub struct BinanceCredentials {
    pub api_key: Secret<String>,
    pub secret: Secret<String>,
}

impl BinanceCredentials {
    pub fn new(api_key: Secret<String>, secret: Secret<String>) -> Self {
        Self { api_key, secret }
    }
}

impl fmt::Debug for BinanceCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BinanceCredentials")
            .field("api_key", &"[REDACTED]")
            .field("secret", &"[REDACTED]")
            .finish()
    }
}

pub(crate) fn validate_credentials(creds: &BinanceCredentials) -> Result<(), ConnectorError> {
    let api_key = creds.api_key.expose();
    if !is_clean_header_value(api_key) {
        return Err(ConnectorError::invalid_config("invalid_binance_api_key"));
    }
    if creds.secret.expose().is_empty() {
        return Err(ConnectorError::invalid_config("empty_binance_secret"));
    }
    Ok(())
}

pub(crate) fn validate_recv_window_ms(recv_window_ms: u64) -> Result<(), ConnectorError> {
    if recv_window_ms == 0 || recv_window_ms > MAX_BINANCE_RECV_WINDOW_MS {
        return Err(ConnectorError::invalid_config(
            "invalid_binance_recv_window_ms",
        ));
    }
    Ok(())
}

pub(crate) fn unix_millis(instant: UtcInstant) -> Result<u64, ConnectorError> {
    let nanos = instant.utc().unix_timestamp_nanos();
    if nanos < 0 {
        return Err(ConnectorError::ClockFailure);
    }
    u64::try_from(nanos / 1_000_000).map_err(|_| ConnectorError::ClockFailure)
}

/// Computes lowercase hex `HMAC-SHA256(secret, unsigned_query)` over the exact wire query bytes.
pub(crate) fn sign_query(
    secret: &Secret<String>,
    unsigned_query: &str,
) -> Result<String, ConnectorError> {
    let mut mac = HmacSha256::new_from_slice(secret.expose().as_bytes())
        .map_err(|_| ConnectorError::invalid_config("hmac_key_init_failed"))?;
    mac.update(unsigned_query.as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

/// Encodes `params`, appends `timestamp` and `recvWindow`, and signs the exact wire query bytes.
pub(crate) fn build_signed_query(
    params: &[(&str, &str)],
    timestamp_ms: u64,
    recv_window_ms: u64,
    secret: &Secret<String>,
) -> Result<String, ConnectorError> {
    let mut unsigned = encode_query_string(params);
    if !unsigned.is_empty() {
        unsigned.push('&');
    }
    unsigned.push_str(&format!(
        "timestamp={timestamp_ms}&recvWindow={recv_window_ms}"
    ));
    let signature = sign_query(secret, &unsigned)?;
    Ok(format!("{unsigned}&signature={signature}"))
}

pub(crate) fn build_api_key_headers(
    creds: &BinanceCredentials,
) -> Result<HeaderMap, ConnectorError> {
    let mut headers = HeaderMap::new();
    let value = HeaderValue::from_str(creds.api_key.expose())
        .map_err(|_| ConnectorError::invalid_config("invalid_binance_api_key"))?;
    headers.insert(API_KEY_HEADER, value);
    Ok(headers)
}

pub(crate) fn encode_query_string(params: &[(&str, &str)]) -> String {
    let mut query = String::new();
    for (idx, (key, val)) in params.iter().enumerate() {
        if idx > 0 {
            query.push('&');
        }
        query.push_str(&percent_encode_component(key));
        query.push('=');
        query.push_str(&percent_encode_component(val));
    }
    query
}

pub(crate) fn format_target(path: &str, query: &str) -> String {
    if query.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{query}")
    }
}

fn percent_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(*byte));
        } else {
            out.push('%');
            out.push_str(&hex::encode_upper([*byte]));
        }
    }
    out
}

fn is_clean_header_value(value: &str) -> bool {
    !value.is_empty()
        && value.trim() == value
        && !value.bytes().any(|b| b < 0x20 || b == 0x7f)
        && HeaderValue::from_str(value).is_ok()
}
