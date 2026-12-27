//! DigitalX Open API v2 authentication (`X-KAPI-KEY` + HMAC-SHA256 hex over exact wire bytes).
use std::fmt;

use hmac::{Hmac, Mac};
use qb_http_client::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE};
use qb_types::{time::UtcInstant, Secret};
use sha2::Sha256;

use crate::core::ConnectorError;

type HmacSha256 = Hmac<Sha256>;

/// Authentication signing algorithm declared in the reference client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigitalXAuthType {
    /// HMAC-SHA256 lowercase hex over exact `application/x-www-form-urlencoded` bytes.
    Hmac,
    /// Ed25519 PEM signing (fail-closed: no approved Ed25519 crate in locked workspace manifest).
    Ed25519,
}

/// Redacted DigitalX Open API v2 credentials.
pub struct DigitalXCredentials {
    pub(crate) api_key: Secret<String>,
    pub(crate) secret: Secret<String>,
    pub(crate) auth_type: DigitalXAuthType,
    pub(crate) account_seq: u64,
}

impl DigitalXCredentials {
    pub fn new(api_key: Secret<String>, secret: Secret<String>) -> Self {
        Self {
            api_key,
            secret,
            auth_type: DigitalXAuthType::Hmac,
            account_seq: 1,
        }
    }

    pub fn with_auth_type(mut self, auth_type: DigitalXAuthType) -> Self {
        self.auth_type = auth_type;
        self
    }

    pub fn with_account_seq(mut self, account_seq: u64) -> Self {
        self.account_seq = account_seq;
        self
    }

    pub fn auth_type(&self) -> DigitalXAuthType {
        self.auth_type
    }

    pub fn account_seq(&self) -> u64 {
        self.account_seq
    }
}

impl fmt::Debug for DigitalXCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DigitalXCredentials")
            .field("api_key", &"[REDACTED]")
            .field("secret", &"[REDACTED]")
            .field("auth_type", &self.auth_type)
            .field("account_seq", &self.account_seq)
            .finish()
    }
}

pub(crate) fn validate_digitalx_credentials(
    creds: &DigitalXCredentials,
) -> Result<(), ConnectorError> {
    match creds.auth_type {
        DigitalXAuthType::Hmac => {}
        DigitalXAuthType::Ed25519 => {
            return Err(ConnectorError::unsupported(
                "digitalx_ed25519_unimplemented_without_approved_crate",
            ));
        }
    }
    if creds.account_seq == 0 {
        return Err(ConnectorError::invalid_config(
            "digitalx_invalid_account_seq",
        ));
    }
    if !is_valid_secret_value(creds.api_key.expose())
        || !is_valid_secret_value(creds.secret.expose())
    {
        return Err(ConnectorError::invalid_config(
            "digitalx_invalid_credentials",
        ));
    }
    Ok(())
}

pub(crate) fn is_valid_secret_value(raw: &str) -> bool {
    !raw.is_empty() && raw.trim() == raw && !raw.bytes().any(|b| b < 0x20 || b == 0x7f)
}

pub(crate) fn instant_to_unix_ms(instant: UtcInstant) -> Result<u64, ConnectorError> {
    let nanos = instant.utc().unix_timestamp_nanos();
    if nanos < 0 {
        return Err(ConnectorError::ClockFailure);
    }
    u64::try_from(nanos / 1_000_000).map_err(|_| ConnectorError::ClockFailure)
}

/// Percent-encodes query/form parameters matching `urllib.parse.urlencode` for ASCII inputs.
pub(crate) fn encode_form_params(params: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (idx, (key, val)) in params.iter().enumerate() {
        if idx > 0 {
            out.push('&');
        }
        push_encoded(&mut out, key);
        out.push('=');
        push_encoded(&mut out, val);
    }
    out
}

pub(crate) fn push_encoded(out: &mut String, raw: &str) {
    for byte in raw.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(*byte));
        } else {
            out.push('%');
            out.push_str(&hex::encode_upper([*byte]));
        }
    }
}

/// Computes lowercase hex `HMAC-SHA256(secret, encoded_params)` over the exact wire bytes.
pub(crate) fn sign_digitalx_hmac(
    creds: &DigitalXCredentials,
    encoded_without_sig: &str,
) -> Result<String, ConnectorError> {
    match creds.auth_type {
        DigitalXAuthType::Hmac => {}
        DigitalXAuthType::Ed25519 => {
            return Err(ConnectorError::unsupported(
                "digitalx_ed25519_unimplemented_without_approved_crate",
            ));
        }
    }
    let mut mac = HmacSha256::new_from_slice(creds.secret.expose().as_bytes())
        .map_err(|_| ConnectorError::invalid_config("digitalx_hmac_init_failed"))?;
    mac.update(encoded_without_sig.as_bytes());
    Ok(hex::encode(mac.finalize().into_bytes()))
}

pub(crate) fn build_private_headers(
    creds: &DigitalXCredentials,
    is_post_form: bool,
) -> Result<HeaderMap, ConnectorError> {
    let mut headers = HeaderMap::new();
    let key_name = HeaderName::from_static("x-kapi-key");
    let key_val = HeaderValue::from_str(creds.api_key.expose())
        .map_err(|_| ConnectorError::invalid_config("digitalx_invalid_api_key_header"))?;
    headers.insert(key_name, key_val);
    if is_post_form {
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
    }
    Ok(headers)
}
