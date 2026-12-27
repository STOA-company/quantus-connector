//! Bithumb JWT (`HS256` / `HS512`) + required `timestamp` (Unix ms integer) + SHA-512 `query_hash`.
//!
//! Matches the reference client.
use qb_http_client::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};

use crate::{
    adapters::krw_common::auth::{
        encode_jwt, sha512_hex, url_encode_params, JwtAlg, KrwCredentials,
    },
    core::ConnectorError,
};

/// Signs a Bithumb JWT containing `access_key`, `nonce`, integer `timestamp` (ms),
/// and optional `query_hash`/`query_hash_alg` when `params` is non-empty.
pub fn build_bithumb_jwt(
    creds: &KrwCredentials,
    alg: JwtAlg,
    nonce: &str,
    timestamp_ms: u64,
    params: &[(&str, &str)],
) -> Result<String, ConnectorError> {
    let key_json = serde_json::to_string(creds.api_key.expose())
        .map_err(|_| ConnectorError::invalid_config("bithumb_jwt_payload_serialize_failed"))?;
    let nonce_json = serde_json::to_string(nonce)
        .map_err(|_| ConnectorError::invalid_config("bithumb_jwt_payload_serialize_failed"))?;
    let payload_json = if params.is_empty() {
        format!(r#"{{"access_key":{key_json},"nonce":{nonce_json},"timestamp":{timestamp_ms}}}"#)
    } else {
        let query_hash = sha512_hex(&url_encode_params(params));
        let hash_json = serde_json::to_string(&query_hash)
            .map_err(|_| ConnectorError::invalid_config("bithumb_jwt_payload_serialize_failed"))?;
        format!(
            r#"{{"access_key":{key_json},"nonce":{nonce_json},"timestamp":{timestamp_ms},"query_hash":{hash_json},"query_hash_alg":"SHA512"}}"#
        )
    };
    encode_jwt(alg, creds.api_secret.expose(), &payload_json)
}

pub(crate) fn build_bithumb_auth_headers(
    creds: &KrwCredentials,
    alg: JwtAlg,
    nonce: &str,
    timestamp_ms: u64,
    params: &[(&str, &str)],
    json_content_type: bool,
) -> Result<HeaderMap, ConnectorError> {
    let token = build_bithumb_jwt(creds, alg, nonce, timestamp_ms, params)?;
    let mut headers = HeaderMap::new();
    let auth_val = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| ConnectorError::invalid_config("bithumb_invalid_auth_header"))?;
    headers.insert(AUTHORIZATION, auth_val);
    if json_content_type {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    Ok(headers)
}
