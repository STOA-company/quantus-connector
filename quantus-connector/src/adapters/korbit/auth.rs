//! Korbit v2 param-based HMAC-SHA256 hex signing (`X-KAPI-KEY` header + `timestamp`/`signature`).
//!
//! For GET/DELETE both `timestamp` and `signature` travel in the query string; for POST both
//! travel in the `application/x-www-form-urlencoded` body. The signed message is the exact
//! encoded string sent over the wire, excluding `&signature=...`. Matches the reference client.
use qb_http_client::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE};

use crate::{
    adapters::krw_common::auth::{hmac_sha256_hex, url_encode_params, KrwCredentials},
    core::ConnectorError,
};

pub(crate) const X_KAPI_KEY_HEADER: HeaderName = HeaderName::from_static("x-kapi-key");

/// Builds the exact urlencoded string `<params>&timestamp=<ms>&signature=<hmac_sha256_hex>`.
pub fn sign_korbit_params(
    secret: &str,
    params: &[(&str, &str)],
    timestamp_ms: u64,
) -> Result<String, ConnectorError> {
    let ts_str = timestamp_ms.to_string();
    let mut with_ts = Vec::with_capacity(params.len().saturating_add(1));
    with_ts.extend_from_slice(params);
    with_ts.push(("timestamp", ts_str.as_str()));
    let message = url_encode_params(&with_ts);
    let signature = hmac_sha256_hex(secret, &message)?;
    Ok(format!("{message}&signature={signature}"))
}

pub(crate) fn build_korbit_headers(
    creds: &KrwCredentials,
    form_content_type: bool,
) -> Result<HeaderMap, ConnectorError> {
    let mut headers = HeaderMap::new();
    let key_val = HeaderValue::from_str(creds.api_key.expose())
        .map_err(|_| ConnectorError::invalid_config("korbit_invalid_api_key"))?;
    headers.insert(X_KAPI_KEY_HEADER, key_val);
    if form_content_type {
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
    }
    Ok(headers)
}
