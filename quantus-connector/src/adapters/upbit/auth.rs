//! Upbit JWT (`HS256` / `HS512`) + SHA-512 `query_hash` Authorization header builder.
//!
//! Matches the reference client: omits `timestamp` (unlike Bithumb) and omits
//! `query_hash`/`query_hash_alg` when the request carries no parameters.
use qb_http_client::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE};

use crate::{
    adapters::krw_common::{
        auth::{encode_jwt, sha512_hex, url_encode_params, JwtAlg, KrwCredentials},
        json::serialize_ordered_string_object,
    },
    core::ConnectorError,
};

/// Signs an Upbit JWT string for `params` (empty slice omits `query_hash` & `query_hash_alg`).
pub fn build_upbit_jwt(
    creds: &KrwCredentials,
    alg: JwtAlg,
    nonce: &str,
    params: &[(&str, &str)],
) -> Result<String, ConnectorError> {
    let key = creds.api_key.expose();
    let payload_json = if params.is_empty() {
        serialize_ordered_string_object(&[("access_key", key), ("nonce", nonce)])
    } else {
        // Upbit signs unescaped arrays and ISO timestamps. Wire encoding stays percent-encoded.
        let encoded_query = url_encode_params(params)
            .replace("%5B%5D", "[]")
            .replace("%3A", ":")
            .replace("%2B", "+");
        let query_hash = sha512_hex(&encoded_query);
        serialize_ordered_string_object(&[
            ("access_key", key),
            ("nonce", nonce),
            ("query_hash", &query_hash),
            ("query_hash_alg", "SHA512"),
        ])
    }
    .map_err(|_| ConnectorError::invalid_config("upbit_jwt_payload_serialize_failed"))?;
    encode_jwt(alg, creds.api_secret.expose(), &payload_json)
}

pub(crate) fn build_upbit_auth_headers(
    creds: &KrwCredentials,
    alg: JwtAlg,
    nonce: &str,
    params: &[(&str, &str)],
    json_content_type: bool,
) -> Result<HeaderMap, ConnectorError> {
    let token = build_upbit_jwt(creds, alg, nonce, params)?;
    let mut headers = HeaderMap::new();
    let auth_val = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| ConnectorError::invalid_config("upbit_invalid_auth_header"))?;
    headers.insert(AUTHORIZATION, auth_val);
    if json_content_type {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    }
    Ok(headers)
}
