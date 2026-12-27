//! OKX V5 authentication profile separation (API Key HMAC-SHA256 vs OAuth Bearer), signing, and identifier validation.
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use hmac::{Hmac, Mac};
use qb_http_client::{
    header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION},
    Method,
};
use qb_types::{time::UtcInstant, Secret};
use sha2::Sha256;

use crate::core::{ConnectorError, Mode};

type HmacSha256 = Hmac<Sha256>;

pub(crate) const OK_ACCESS_KEY_HEADER: HeaderName = HeaderName::from_static("ok-access-key");
pub(crate) const OK_ACCESS_SIGN_HEADER: HeaderName = HeaderName::from_static("ok-access-sign");
pub(crate) const OK_ACCESS_TIMESTAMP_HEADER: HeaderName =
    HeaderName::from_static("ok-access-timestamp");
pub(crate) const OK_ACCESS_PASSPHRASE_HEADER: HeaderName =
    HeaderName::from_static("ok-access-passphrase");
pub(crate) const OK_SIMULATED_TRADING_HEADER: HeaderName =
    HeaderName::from_static("x-simulated-trading");
pub(crate) const OK_BROKER_ID_HEADER: HeaderName = HeaderName::from_static("broker-id");

/// Validated OKX broker attribution code matching `[A-Za-z0-9]{1,16}`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OkxBrokerCode(String);

impl OkxBrokerCode {
    /// Parses and validates an approved OKX broker attribution code (`1..=16` ASCII alphanumeric).
    pub fn parse(raw: &str) -> Result<Self, ConnectorError> {
        if !is_valid_broker_code(raw) {
            return Err(ConnectorError::invalid_config("invalid_okx_broker_code"));
        }
        Ok(Self(raw.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Redacted API key credentials for OKX V5 HMAC-SHA256 signing.
#[derive(Debug)]
pub struct OkxApiKeyCredentials {
    pub api_key: Secret<String>,
    pub secret: Secret<String>,
    pub passphrase: Secret<String>,
}

impl OkxApiKeyCredentials {
    pub fn new(
        api_key: Secret<String>,
        secret: Secret<String>,
        passphrase: Secret<String>,
    ) -> Self {
        Self {
            api_key,
            secret,
            passphrase,
        }
    }
}

/// Redacted OAuth Bearer credentials for OKX V5 OAuth broker sessions.
#[derive(Debug)]
pub struct OkxOAuthCredentials {
    pub access_token: Secret<String>,
}

impl OkxOAuthCredentials {
    pub fn new(access_token: Secret<String>) -> Self {
        Self { access_token }
    }
}

/// Type-level separation between OKX API key auth and OAuth Bearer auth (zero cross-fallback).
#[derive(Debug)]
pub enum OkxAuthProfile {
    ApiKey(OkxApiKeyCredentials),
    OAuth(OkxOAuthCredentials),
}

impl OkxAuthProfile {
    pub fn is_api_key(&self) -> bool {
        matches!(self, Self::ApiKey(_))
    }

    pub fn is_oauth(&self) -> bool {
        matches!(self, Self::OAuth(_))
    }
}

pub(crate) fn is_valid_broker_code(value: &str) -> bool {
    !value.is_empty() && value.len() <= 16 && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

pub(crate) fn is_valid_cl_ord_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 32 && value.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

pub(crate) fn is_valid_inst_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && !value.starts_with('-')
        && !value.ends_with('-')
}

pub(crate) fn normalize_asset_ccy(asset: &str) -> Result<String, ConnectorError> {
    if asset.is_empty()
        || asset.len() > 32
        || !asset.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        return Err(ConnectorError::invalid_config("invalid_okx_asset"));
    }
    Ok(asset.to_ascii_uppercase())
}

pub(crate) fn validate_auth_profile(profile: &OkxAuthProfile) -> Result<(), ConnectorError> {
    match profile {
        OkxAuthProfile::ApiKey(creds) => {
            if !is_clean_header_secret(creds.api_key.expose()) {
                return Err(ConnectorError::invalid_config("invalid_okx_api_key"));
            }
            if creds.secret.expose().is_empty() {
                return Err(ConnectorError::invalid_config("empty_okx_secret"));
            }
            if !is_clean_header_secret(creds.passphrase.expose()) {
                return Err(ConnectorError::invalid_config("invalid_okx_passphrase"));
            }
            Ok(())
        }
        OkxAuthProfile::OAuth(creds) => {
            let token = creds.access_token.expose();
            if !is_clean_bearer_token(token) {
                return Err(ConnectorError::invalid_config(
                    "invalid_okx_oauth_access_token",
                ));
            }
            Ok(())
        }
    }
}

fn is_clean_header_secret(value: &str) -> bool {
    !value.is_empty()
        && !value.bytes().any(|b| b < 0x20 || b == 0x7f)
        && HeaderValue::from_str(value).is_ok()
}

fn is_clean_bearer_token(token: &str) -> bool {
    !token.is_empty()
        && !token.bytes().any(|b| b <= 0x20 || b >= 0x7f)
        && HeaderValue::from_str(&format!("Bearer {token}")).is_ok()
}

pub(crate) fn format_okx_timestamp(instant: UtcInstant) -> Result<String, ConnectorError> {
    let dt = instant.utc();
    let year = dt.year();
    if !(0..=9999).contains(&year) {
        return Err(ConnectorError::ClockFailure);
    }
    let month = u8::from(dt.month());
    let day = dt.day();
    let hour = dt.hour();
    let minute = dt.minute();
    let second = dt.second();
    let millis = dt.millisecond();
    Ok(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z"
    ))
}

pub(crate) fn sign_okx_request(
    secret: &Secret<String>,
    timestamp: &str,
    method: &str,
    request_path_with_query: &str,
    body: &str,
) -> Result<String, ConnectorError> {
    let mut mac = HmacSha256::new_from_slice(secret.expose().as_bytes())
        .map_err(|_| ConnectorError::invalid_config("hmac_key_init_failed"))?;
    let prehash = format!("{timestamp}{method}{request_path_with_query}{body}");
    mac.update(prehash.as_bytes());
    Ok(BASE64_STANDARD.encode(mac.finalize().into_bytes()))
}

pub(crate) fn build_okx_auth_headers(
    profile: &OkxAuthProfile,
    mode: Mode,
    method: &Method,
    request_path_with_query: &str,
    body: &str,
    observed_at: UtcInstant,
) -> Result<HeaderMap, ConnectorError> {
    let mut headers = HeaderMap::new();
    match profile {
        OkxAuthProfile::ApiKey(creds) => {
            let ts = format_okx_timestamp(observed_at)?;
            let sig = sign_okx_request(
                &creds.secret,
                &ts,
                method.as_str(),
                request_path_with_query,
                body,
            )?;
            let key_val = HeaderValue::from_str(creds.api_key.expose())
                .map_err(|_| ConnectorError::invalid_config("invalid_okx_api_key"))?;
            let sign_val = HeaderValue::from_str(&sig)
                .map_err(|_| ConnectorError::invalid_config("invalid_okx_signature"))?;
            let ts_val = HeaderValue::from_str(&ts)
                .map_err(|_| ConnectorError::invalid_config("invalid_okx_timestamp"))?;
            let pass_val = HeaderValue::from_str(creds.passphrase.expose())
                .map_err(|_| ConnectorError::invalid_config("invalid_okx_passphrase"))?;
            headers.insert(OK_ACCESS_KEY_HEADER, key_val);
            headers.insert(OK_ACCESS_SIGN_HEADER, sign_val);
            headers.insert(OK_ACCESS_TIMESTAMP_HEADER, ts_val);
            headers.insert(OK_ACCESS_PASSPHRASE_HEADER, pass_val);
            if matches!(mode, Mode::Paper | Mode::Demo) {
                headers.insert(OK_SIMULATED_TRADING_HEADER, HeaderValue::from_static("1"));
            }
            Ok(headers)
        }
        OkxAuthProfile::OAuth(creds) => {
            let bearer = format!("Bearer {}", creds.access_token.expose());
            let auth_val = HeaderValue::from_str(&bearer)
                .map_err(|_| ConnectorError::invalid_config("invalid_okx_oauth_access_token"))?;
            headers.insert(AUTHORIZATION, auth_val);
            if matches!(mode, Mode::Paper | Mode::Demo) {
                headers.insert(OK_SIMULATED_TRADING_HEADER, HeaderValue::from_static("1"));
            }
            Ok(headers)
        }
    }
}
