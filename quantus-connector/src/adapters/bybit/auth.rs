//! Bybit V5 HMAC-SHA256 authentication headers and redacted credentials.
use std::fmt;

use hmac::{Hmac, Mac};
use qb_http_client::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE, REFERER};
use qb_types::{time::UtcInstant, Secret};
use sha2::Sha256;

use crate::core::{is_clean_text, ConnectorError};

type HmacSha256 = Hmac<Sha256>;

/// Default Bybit V5 receive window in milliseconds (`5000`).
pub const DEFAULT_BYBIT_RECV_WINDOW: &str = "5000";

/// Local replay-safety bound: a signed request must not stay valid for longer than one minute.
const MAX_BYBIT_RECV_WINDOW_MS: u64 = 60_000;

pub(crate) const X_BAPI_API_KEY_HEADER: HeaderName = HeaderName::from_static("x-bapi-api-key");
pub(crate) const X_BAPI_TIMESTAMP_HEADER: HeaderName = HeaderName::from_static("x-bapi-timestamp");
pub(crate) const X_BAPI_RECV_WINDOW_HEADER: HeaderName =
    HeaderName::from_static("x-bapi-recv-window");
pub(crate) const X_BAPI_SIGN_HEADER: HeaderName = HeaderName::from_static("x-bapi-sign");
pub(crate) const X_BAPI_REFERER_HEADER: HeaderName = HeaderName::from_static("x-bapi-referer");

/// Redacted API key and secret for Bybit V5 HMAC-SHA256 signing.
pub struct BybitCredentials {
    pub api_key: Secret<String>,
    pub api_secret: Secret<String>,
}

impl BybitCredentials {
    pub fn new(api_key: Secret<String>, api_secret: Secret<String>) -> Self {
        Self {
            api_key,
            api_secret,
        }
    }
}

impl fmt::Debug for BybitCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BybitCredentials")
            .field("api_key", &"[REDACTED]")
            .field("api_secret", &"[REDACTED]")
            .finish()
    }
}

pub(crate) fn validate_credentials(creds: &BybitCredentials) -> Result<(), ConnectorError> {
    let api_key = creds.api_key.expose();
    if !is_clean_header_value(api_key) {
        return Err(ConnectorError::invalid_config("invalid_bybit_api_key"));
    }
    if creds.api_secret.expose().is_empty() {
        return Err(ConnectorError::invalid_config("empty_bybit_api_secret"));
    }
    Ok(())
}

pub(crate) fn validate_recv_window(recv_window: &str) -> Result<(), ConnectorError> {
    if recv_window.is_empty()
        || recv_window.len() > 8
        || !recv_window.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(ConnectorError::invalid_config("invalid_bybit_recv_window"));
    }
    let parsed = recv_window
        .parse::<u64>()
        .map_err(|_| ConnectorError::invalid_config("invalid_bybit_recv_window"))?;
    if parsed == 0 || parsed > MAX_BYBIT_RECV_WINDOW_MS {
        return Err(ConnectorError::invalid_config("invalid_bybit_recv_window"));
    }
    Ok(())
}

pub(crate) fn validate_referer(referer: &str) -> Result<(), ConnectorError> {
    if !is_clean_text(referer) || HeaderValue::from_str(referer).is_err() {
        return Err(ConnectorError::invalid_config("invalid_bybit_referer"));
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

/// Computes lowercase hex `HMAC-SHA256(secret, timestamp_ms + api_key + recv_window + payload)`.
pub(crate) fn sign_bybit_payload(
    creds: &BybitCredentials,
    timestamp_ms: &str,
    recv_window: &str,
    payload: &str,
) -> Result<String, ConnectorError> {
    let mut mac = HmacSha256::new_from_slice(creds.api_secret.expose().as_bytes())
        .map_err(|_| ConnectorError::invalid_config("bybit_hmac_init_failed"))?;
    mac.update(timestamp_ms.as_bytes());
    mac.update(creds.api_key.expose().as_bytes());
    mac.update(recv_window.as_bytes());
    mac.update(payload.as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

pub(crate) fn build_public_headers(referer: Option<&str>) -> Result<HeaderMap, ConnectorError> {
    let mut headers = HeaderMap::new();
    if let Some(ref_val) = referer {
        let header_val = HeaderValue::from_str(ref_val)
            .map_err(|_| ConnectorError::invalid_config("invalid_bybit_referer"))?;
        headers.insert(REFERER, header_val);
    }
    Ok(headers)
}

/// Adds the optional order attribution header without changing Referer.
pub(crate) fn attach_order_attribution(
    headers: &mut HeaderMap,
    attribution: Option<&crate::BybitRefererCode>,
) -> Result<(), ConnectorError> {
    if let Some(code) = attribution {
        let header_val = HeaderValue::from_str(code.as_str())
            .map_err(|_| ConnectorError::invalid_config("invalid_bybit_referer_header"))?;
        headers.insert(X_BAPI_REFERER_HEADER, header_val);
    }
    Ok(())
}

pub(crate) fn build_signed_headers(
    creds: &BybitCredentials,
    recv_window: &str,
    referer: Option<&str>,
    observed_at: UtcInstant,
    payload: &str,
    json_content_type: bool,
) -> Result<HeaderMap, ConnectorError> {
    let ts = unix_millis(observed_at)?.to_string();
    let signature = sign_bybit_payload(creds, &ts, recv_window, payload)?;
    let mut headers = build_public_headers(referer)?;
    let key_val = HeaderValue::from_str(creds.api_key.expose())
        .map_err(|_| ConnectorError::invalid_config("invalid_bybit_api_key"))?;
    let ts_val = HeaderValue::from_str(&ts)
        .map_err(|_| ConnectorError::invalid_config("invalid_bybit_timestamp"))?;
    let rw_val = HeaderValue::from_str(recv_window)
        .map_err(|_| ConnectorError::invalid_config("invalid_bybit_recv_window"))?;
    let sig_val = HeaderValue::from_str(&signature)
        .map_err(|_| ConnectorError::invalid_config("invalid_bybit_signature"))?;
    headers.insert(X_BAPI_API_KEY_HEADER, key_val);
    headers.insert(X_BAPI_TIMESTAMP_HEADER, ts_val);
    headers.insert(X_BAPI_RECV_WINDOW_HEADER, rw_val);
    headers.insert(X_BAPI_SIGN_HEADER, sig_val);
    if json_content_type {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    Ok(headers)
}

fn is_clean_header_value(value: &str) -> bool {
    !value.is_empty()
        && value.trim() == value
        && !value.bytes().any(|b| b < 0x20 || b == 0x7f)
        && HeaderValue::from_str(value).is_ok()
}
