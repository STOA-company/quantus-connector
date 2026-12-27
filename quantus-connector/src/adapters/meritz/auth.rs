//! Meritz Bearer token & MAC header validation and KST date helpers.
use std::fmt;

use qb_http_client::header::HeaderValue;
use qb_types::{time::UtcInstant, Secret};

use crate::core::ConnectorError;

/// Official Meritz example refreshes tokens 60 seconds before expiry.
pub const MERITZ_TOKEN_EXPIRY_MARGIN_SECS: i64 = 60;

const KST_OFFSET_SECS: i64 = 9 * 3600;
const SECS_PER_DAY: i64 = 86_400;

/// Stored Meritz credentials (`app_key`, optional `app_secret`/`token`, mandatory 12-hex `mac_address`).
pub struct MeritzCredentials {
    pub app_key: Secret<String>,
    pub app_secret: Option<Secret<String>>,
    pub token: Option<Secret<String>>,
    pub token_type: String,
    pub expires_at_unix_secs: Option<i64>,
    pub mac_address: String,
}

impl MeritzCredentials {
    pub fn with_token(
        app_key: Secret<String>,
        token: Secret<String>,
        mac_address: impl Into<String>,
    ) -> Self {
        Self {
            app_key,
            app_secret: None,
            token: Some(token),
            token_type: "Bearer".to_owned(),
            expires_at_unix_secs: None,
            mac_address: mac_address.into(),
        }
    }

    pub fn with_app_secret(mut self, app_secret: Secret<String>) -> Self {
        self.app_secret = Some(app_secret);
        self
    }

    pub fn with_token_type(mut self, token_type: impl Into<String>) -> Self {
        self.token_type = token_type.into();
        self
    }

    pub fn with_expires_at_unix_secs(mut self, unix_secs: i64) -> Self {
        self.expires_at_unix_secs = Some(unix_secs);
        self
    }
}

impl fmt::Debug for MeritzCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeritzCredentials")
            .field("app_key", &"[REDACTED]")
            .field("has_app_secret", &self.app_secret.is_some())
            .field("has_token", &self.token.is_some())
            .field("token_type", &self.token_type)
            .field("has_expires_at", &self.expires_at_unix_secs.is_some())
            .field(
                "mac_address_valid",
                &is_valid_mac_address(&self.mac_address),
            )
            .finish()
    }
}

/// Validated runtime Meritz auth material (Bearer token + registered 12-uppercase-hex MAC).
pub(crate) struct ValidatedMeritzAuth {
    authorization: Secret<String>,
    mac_address: HeaderValue,
    expires_at_unix_secs: Option<i64>,
}

impl ValidatedMeritzAuth {
    pub(crate) fn from_credentials(creds: &MeritzCredentials) -> Result<Self, ConnectorError> {
        validate_app_key(creds.app_key.expose())?;
        if let Some(secret) = &creds.app_secret {
            validate_app_secret(secret.expose())?;
        }
        if !creds.token_type.eq_ignore_ascii_case("bearer") {
            return Err(ConnectorError::invalid_config(
                "meritz_unsupported_token_type",
            ));
        }
        if !is_valid_mac_address(&creds.mac_address) {
            return Err(ConnectorError::invalid_config("meritz_invalid_mac_address"));
        }
        let mac_address = HeaderValue::from_str(&creds.mac_address)
            .map_err(|_| ConnectorError::invalid_config("meritz_invalid_mac_address"))?;
        if creds.token.is_none() && creds.app_secret.is_none() {
            return Err(ConnectorError::invalid_config(
                "meritz_missing_token_and_app_secret",
            ));
        }
        let Some(token_secret) = &creds.token else {
            return Err(ConnectorError::invalid_config(
                "meritz_missing_access_token",
            ));
        };
        let raw_token = token_secret.expose();
        if raw_token.trim().is_empty() || raw_token.trim() != raw_token {
            return Err(ConnectorError::invalid_config("meritz_invalid_token"));
        }
        let header_value = normalize_bearer_header(raw_token)?;
        HeaderValue::from_str(&header_value)
            .map_err(|_| ConnectorError::invalid_config("meritz_invalid_token_header"))?;
        Ok(Self {
            authorization: Secret::new(header_value),
            mac_address,
            expires_at_unix_secs: creds.expires_at_unix_secs,
        })
    }

    pub(crate) fn check_not_expiring(&self, now: UtcInstant) -> Result<(), &'static str> {
        if let Some(expires_at) = self.expires_at_unix_secs {
            let cutoff = expires_at.saturating_sub(MERITZ_TOKEN_EXPIRY_MARGIN_SECS);
            if now.utc().unix_timestamp() >= cutoff {
                return Err("meritz_token_expired_or_expiring");
            }
        }
        Ok(())
    }

    pub(crate) fn authorization_header(&self) -> Result<HeaderValue, &'static str> {
        HeaderValue::from_str(self.authorization.expose()).map_err(|_| "meritz_invalid_token")
    }

    pub(crate) fn mac_header(&self) -> HeaderValue {
        self.mac_address.clone()
    }
}

pub(crate) fn is_valid_mac_address(raw: &str) -> bool {
    raw.len() == 12
        && raw
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'A'..=b'F'))
}

pub(crate) fn validate_app_key(raw: &str) -> Result<(), ConnectorError> {
    if raw.trim().is_empty() || raw.trim() != raw || raw.len() > 36 {
        return Err(ConnectorError::invalid_config("meritz_invalid_app_key"));
    }
    Ok(())
}

pub(crate) fn validate_app_secret(raw: &str) -> Result<(), ConnectorError> {
    if raw.trim().is_empty() || raw.trim() != raw || raw.len() > 36 {
        return Err(ConnectorError::invalid_config("meritz_invalid_app_secret"));
    }
    Ok(())
}

fn normalize_bearer_header(raw_token: &str) -> Result<String, ConnectorError> {
    let mut parts = raw_token.splitn(2, ' ');
    let first = parts.next().unwrap_or("");
    let rest = parts.next();
    if first.eq_ignore_ascii_case("bearer") {
        let Some(token_part) = rest.map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(ConnectorError::invalid_config("meritz_invalid_token"));
        };
        Ok(format!("Bearer {token_part}"))
    } else {
        Ok(format!("Bearer {raw_token}"))
    }
}

/// Formats `instant` plus `day_offset` (e.g. `-3`, `0`, `+1`) as KST `YYYYMMDD`.
pub(crate) fn kst_date_offset_yyyymmdd(instant: UtcInstant, day_offset: i64) -> String {
    let kst_secs = instant.utc().unix_timestamp() + KST_OFFSET_SECS;
    let unix_days = kst_secs.div_euclid(SECS_PER_DAY) + day_offset;
    let (year, month, day) = civil_from_days(unix_days);
    format!("{year:04}{month:02}{day:02}")
}

fn civil_from_days(unix_days: i64) -> (i64, i64, i64) {
    let z = unix_days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}
