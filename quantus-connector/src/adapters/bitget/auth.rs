//! Bitget V2/V3 HMAC-SHA256 Base64 authentication headers and redacted credentials.
use std::fmt;

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine};
use hmac::{Hmac, Mac};
use qb_http_client::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE};
use qb_types::{time::UtcInstant, Secret};
use sha2::Sha256;

use crate::core::{is_clean_text, ConnectorError};

type HmacSha256 = Hmac<Sha256>;

pub(crate) const ACCESS_KEY_HEADER: HeaderName = HeaderName::from_static("access-key");
pub(crate) const ACCESS_SIGN_HEADER: HeaderName = HeaderName::from_static("access-sign");
pub(crate) const ACCESS_TIMESTAMP_HEADER: HeaderName = HeaderName::from_static("access-timestamp");
pub(crate) const ACCESS_PASSPHRASE_HEADER: HeaderName =
    HeaderName::from_static("access-passphrase");
pub(crate) const LOCALE_HEADER: HeaderName = HeaderName::from_static("locale");
pub(crate) const PAPTRADING_HEADER: HeaderName = HeaderName::from_static("paptrading");
pub(crate) const CHANNEL_API_CODE_HEADER: HeaderName =
    HeaderName::from_static("x-channel-api-code");

/// Redacted API key, secret, and passphrase for Bitget HMAC-SHA256 Base64 signing.
pub struct BitgetCredentials {
    pub api_key: Secret<String>,
    pub api_secret: Secret<String>,
    pub passphrase: Secret<String>,
}

impl BitgetCredentials {
    pub fn new(
        api_key: Secret<String>,
        api_secret: Secret<String>,
        passphrase: Secret<String>,
    ) -> Self {
        Self {
            api_key,
            api_secret,
            passphrase,
        }
    }
}

impl fmt::Debug for BitgetCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BitgetCredentials")
            .field("api_key", &"[REDACTED]")
            .field("api_secret", &"[REDACTED]")
            .field("passphrase", &"[REDACTED]")
            .finish()
    }
}

pub(crate) fn validate_credentials(creds: &BitgetCredentials) -> Result<(), ConnectorError> {
    if !is_clean_header_value(creds.api_key.expose()) {
        return Err(ConnectorError::invalid_config("invalid_bitget_api_key"));
    }
    if creds.api_secret.expose().is_empty() {
        return Err(ConnectorError::invalid_config("empty_bitget_api_secret"));
    }
    if !is_clean_header_value(creds.passphrase.expose()) {
        return Err(ConnectorError::invalid_config("invalid_bitget_passphrase"));
    }
    Ok(())
}

pub(crate) fn validate_broker_id(broker_id: &str) -> Result<(), ConnectorError> {
    if !is_clean_text(broker_id) || HeaderValue::from_str(broker_id).is_err() {
        return Err(ConnectorError::invalid_config("invalid_bitget_broker_id"));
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

/// Computes `BASE64(HMAC-SHA256(secret, timestamp_ms + METHOD + request_path + body))`.
///
/// `request_path` MUST include the literal `?query` string for GET calls, matching the reference client.
pub(crate) fn sign_bitget_payload(
    creds: &BitgetCredentials,
    timestamp_ms: &str,
    method: &str,
    request_path: &str,
    body: &str,
) -> Result<String, ConnectorError> {
    let mut mac = HmacSha256::new_from_slice(creds.api_secret.expose().as_bytes())
        .map_err(|_| ConnectorError::invalid_config("bitget_hmac_init_failed"))?;
    mac.update(timestamp_ms.as_bytes());
    mac.update(method.to_ascii_uppercase().as_bytes());
    mac.update(request_path.as_bytes());
    mac.update(body.as_bytes());
    Ok(BASE64_STANDARD.encode(mac.finalize().into_bytes()))
}

pub(crate) fn build_public_headers(broker_id: Option<&str>) -> Result<HeaderMap, ConnectorError> {
    let mut headers = HeaderMap::new();
    if let Some(code) = broker_id {
        let header_val = HeaderValue::from_str(code)
            .map_err(|_| ConnectorError::invalid_config("invalid_bitget_broker_id"))?;
        headers.insert(CHANNEL_API_CODE_HEADER, header_val);
    }
    Ok(headers)
}

/// Builds Bitget V2/V3 signed headers; attaches `paptrading: 1` on every private call when `demo`.
pub(crate) fn build_signed_headers(
    creds: &BitgetCredentials,
    broker_id: Option<&str>,
    demo: bool,
    observed_at: UtcInstant,
    method: &str,
    request_path: &str,
    body: &str,
) -> Result<HeaderMap, ConnectorError> {
    let ts = unix_millis(observed_at)?.to_string();
    let signature = sign_bitget_payload(creds, &ts, method, request_path, body)?;
    let mut headers = build_public_headers(broker_id)?;
    let key_val = HeaderValue::from_str(creds.api_key.expose())
        .map_err(|_| ConnectorError::invalid_config("invalid_bitget_api_key"))?;
    let ts_val = HeaderValue::from_str(&ts)
        .map_err(|_| ConnectorError::invalid_config("invalid_bitget_timestamp"))?;
    let sig_val = HeaderValue::from_str(&signature)
        .map_err(|_| ConnectorError::invalid_config("invalid_bitget_signature"))?;
    let pass_val = HeaderValue::from_str(creds.passphrase.expose())
        .map_err(|_| ConnectorError::invalid_config("invalid_bitget_passphrase"))?;
    headers.insert(ACCESS_KEY_HEADER, key_val);
    headers.insert(ACCESS_SIGN_HEADER, sig_val);
    headers.insert(ACCESS_TIMESTAMP_HEADER, ts_val);
    headers.insert(ACCESS_PASSPHRASE_HEADER, pass_val);
    headers.insert(LOCALE_HEADER, HeaderValue::from_static("en-US"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if demo {
        headers.insert(PAPTRADING_HEADER, HeaderValue::from_static("1"));
    }
    Ok(headers)
}

fn is_clean_header_value(value: &str) -> bool {
    !value.is_empty()
        && value.trim() == value
        && !value.bytes().any(|b| b < 0x20 || b == 0x7f)
        && HeaderValue::from_str(value).is_ok()
}
