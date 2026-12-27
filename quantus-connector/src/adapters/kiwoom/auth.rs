//! Kiwoom Bearer token validation, 14-digit KST `expires_dt` 5-minute early expiry, and explicit `au10001` issuance.
use std::fmt;

use qb_http_client::{
    header::{HeaderMap, HeaderValue, CONTENT_TYPE},
    Method, NoRetry, StatusCode,
};
use qb_types::{
    time::{Deadline, UtcInstant},
    Observed, Secret,
};
use serde_json::{json, Value};

use crate::{
    adapters::kiwoom::{
        env::{require_allowed_kiwoom_origin, require_mock_env, KiwoomEnv},
        errors::classify_read_return_code,
        json::parse_json_reject_duplicate_keys,
        types::KiwoomCredentials,
    },
    core::{
        classify_http_error, normalize_origin, read_body_bounded, ConnectorError,
        MAX_RESPONSE_BYTES,
    },
};

/// Conservative early-expiry margin (5 minutes) applied against 14-digit KST `expires_dt`.
pub const KIWOOM_TOKEN_EXPIRY_MARGIN_SECS: i64 = 300;

/// OAuth2 client-credentials token issuance path (`au10001`; no `api-id` header).
pub const KIWOOM_OAUTH_TOKEN_PATH: &str = "/oauth2/token";

const KST_OFFSET_SECS: i64 = 9 * 3600;
const SECS_PER_DAY: i64 = 86_400;

/// Validated stored Kiwoom Bearer authorization material (zero automatic re-issuance).
pub(crate) struct ValidatedKiwoomAuth {
    authorization: Secret<String>,
    expires_at_unix_secs: Option<i64>,
}

impl ValidatedKiwoomAuth {
    pub(crate) fn from_credentials(creds: &KiwoomCredentials) -> Result<Self, ConnectorError> {
        let raw_token = creds.token.expose();
        if raw_token.trim().is_empty() || raw_token.trim() != raw_token {
            return Err(ConnectorError::invalid_config("kiwoom_invalid_token"));
        }
        let app_key = creds.app_key.expose();
        if app_key.trim().is_empty() || app_key.trim() != app_key {
            return Err(ConnectorError::invalid_config("kiwoom_invalid_app_key"));
        }
        if !creds.token_type.eq_ignore_ascii_case("bearer") {
            return Err(ConnectorError::invalid_config(
                "kiwoom_unsupported_token_type",
            ));
        }
        let header_value = normalize_bearer_header(raw_token)?;
        HeaderValue::from_str(&header_value)
            .map_err(|_| ConnectorError::invalid_config("kiwoom_invalid_token_header"))?;
        let expires_at_unix_secs = match &creds.expires_dt {
            Some(raw_dt) => Some(parse_kiwoom_expires_dt_unix_secs(raw_dt)?),
            None => None,
        };
        Ok(Self {
            authorization: Secret::new(header_value),
            expires_at_unix_secs,
        })
    }

    pub(crate) fn require_expires_dt(&self) -> Result<(), &'static str> {
        self.expires_at_unix_secs
            .map(|_| ())
            .ok_or("kiwoom_write_requires_expires_dt")
    }

    /// Rejects requests when `now >= expires_at - 300s` (5-minute early margin), 0 HTTP calls.
    pub(crate) fn check_not_expiring(&self, now: UtcInstant) -> Result<(), &'static str> {
        if let Some(expires_at) = self.expires_at_unix_secs {
            let cutoff = expires_at.saturating_sub(KIWOOM_TOKEN_EXPIRY_MARGIN_SECS);
            if now.utc().unix_timestamp() >= cutoff {
                return Err("kiwoom_token_expired_or_expiring");
            }
        }
        Ok(())
    }

    pub(crate) fn authorization_header(&self) -> Result<HeaderValue, &'static str> {
        HeaderValue::from_str(self.authorization.expose()).map_err(|_| "kiwoom_invalid_token")
    }
}

fn normalize_bearer_header(raw_token: &str) -> Result<String, ConnectorError> {
    let mut parts = raw_token.splitn(2, ' ');
    let first = parts.next().unwrap_or("");
    let rest = parts.next();
    if first.eq_ignore_ascii_case("bearer") {
        let Some(token_part) = rest.map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(ConnectorError::invalid_config("kiwoom_invalid_token"));
        };
        Ok(format!("Bearer {token_part}"))
    } else {
        Ok(format!("Bearer {raw_token}"))
    }
}

/// Parses a 14-digit KST `YYYYMMDDHHMMSS` timestamp into UTC Unix seconds.
pub(crate) fn parse_kiwoom_expires_dt_unix_secs(raw: &str) -> Result<i64, ConnectorError> {
    if raw.len() != 14 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ConnectorError::invalid_config("kiwoom_invalid_expires_dt"));
    }
    let mut d = raw.bytes().map(|b| i64::from(b - b'0'));
    let year = take_num(&mut d, 4)?;
    let month = take_num(&mut d, 2)?;
    let day = take_num(&mut d, 2)?;
    let hour = take_num(&mut d, 2)?;
    let minute = take_num(&mut d, 2)?;
    let second = take_num(&mut d, 2)?;

    if !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=59).contains(&second)
    {
        return Err(ConnectorError::invalid_config("kiwoom_invalid_expires_dt"));
    }
    if day < 1 || day > days_in_month(year, month) {
        return Err(ConnectorError::invalid_config("kiwoom_invalid_expires_dt"));
    }
    let days = days_from_civil(year, month, day);
    let kst_secs = days
        .checked_mul(SECS_PER_DAY)
        .and_then(|s| s.checked_add(hour * 3600 + minute * 60 + second))
        .ok_or_else(|| ConnectorError::invalid_config("kiwoom_invalid_expires_dt"))?;
    Ok(kst_secs - KST_OFFSET_SECS)
}

/// Formats `instant` as today's KST calendar date `YYYYMMDD` using pure integer arithmetic.
pub(crate) fn kst_today_yyyymmdd(instant: UtcInstant) -> String {
    let kst_secs = instant.utc().unix_timestamp() + KST_OFFSET_SECS;
    let (year, month, day) = civil_from_days(kst_secs.div_euclid(SECS_PER_DAY));
    format!("{year:04}{month:02}{day:02}")
}

fn take_num<I: Iterator<Item = i64>>(iter: &mut I, count: usize) -> Result<i64, ConnectorError> {
    let mut acc = 0_i64;
    for _ in 0..count {
        acc = acc * 10
            + iter
                .next()
                .ok_or_else(|| ConnectorError::invalid_config("kiwoom_invalid_expires_dt"))?;
    }
    Ok(acc)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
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

/// Explicit `au10001` token issuance request (`Mock` only; `secret_key` never stored).
pub struct KiwoomTokenIssueRequest {
    pub env: KiwoomEnv,
    pub base_url: Option<String>,
    pub app_key: Secret<String>,
    pub secret_key: Secret<String>,
}

impl KiwoomTokenIssueRequest {
    pub fn mock(app_key: Secret<String>, secret_key: Secret<String>) -> Self {
        Self {
            env: KiwoomEnv::Mock,
            base_url: None,
            app_key,
            secret_key,
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }
}

impl fmt::Debug for KiwoomTokenIssueRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KiwoomTokenIssueRequest")
            .field("env", &self.env)
            .field("base_url", &self.base_url)
            .field("app_key", &"[REDACTED]")
            .field("secret_key", &"[REDACTED]")
            .finish()
    }
}

/// Verbatim token tuple issued by explicit `au10001` (`POST /oauth2/token`).
pub struct KiwoomIssuedToken {
    pub token: Secret<String>,
    pub token_type: String,
    pub expires_dt: String,
}

impl KiwoomIssuedToken {
    pub fn into_credentials(self, app_key: Secret<String>) -> KiwoomCredentials {
        KiwoomCredentials {
            token: self.token,
            token_type: self.token_type,
            app_key,
            expires_dt: Some(self.expires_dt),
        }
    }
}

impl fmt::Debug for KiwoomIssuedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KiwoomIssuedToken")
            .field("token", &"[REDACTED]")
            .field("token_type", &self.token_type)
            .field("expires_dt", &self.expires_dt)
            .finish()
    }
}

/// Explicitly issues a Kiwoom OAuth2 token (`au10001`, `POST /oauth2/token`, no `api-id` header).
///
/// Blocked on `KiwoomEnv::Prod` and `api.kiwoom.com` (`kiwoom_live_mode_forbidden`, 0 HTTP calls).
/// Never stores or logs `secret_key`, and validates 14-digit KST `expires_dt` and Bearer `token_type`.
pub async fn issue_kiwoom_token(
    request: &KiwoomTokenIssueRequest,
    deadline: Deadline,
) -> Result<Observed<KiwoomIssuedToken>, ConnectorError> {
    require_mock_env(request.env)?;
    let raw_origin = request
        .base_url
        .as_deref()
        .unwrap_or_else(|| request.env.base_url());
    require_allowed_kiwoom_origin(raw_origin)?;
    let origin = normalize_origin(raw_origin, KIWOOM_OAUTH_TOKEN_PATH)?;
    require_allowed_kiwoom_origin(&origin)?;
    request_kiwoom_token(&origin, &request.app_key, &request.secret_key, deadline).await
}

/// The `au10001` exchange itself. The caller has already pinned `origin`.
pub(crate) async fn request_kiwoom_token(
    origin: &str,
    app_key: &Secret<String>,
    secret_key: &Secret<String>,
    deadline: Deadline,
) -> Result<Observed<KiwoomIssuedToken>, ConnectorError> {
    let app_key = app_key.expose();
    let secret_key = secret_key.expose();
    if app_key.trim().is_empty() || app_key.trim() != app_key {
        return Err(ConnectorError::invalid_config("kiwoom_invalid_app_key"));
    }
    if secret_key.trim().is_empty() || secret_key.trim() != secret_key {
        return Err(ConnectorError::invalid_config("kiwoom_invalid_secret_key"));
    }
    let body = serde_json::to_vec(&json!({
        "grant_type": "client_credentials",
        "appkey": app_key,
        "secretkey": secret_key,
    }))
    .map_err(|_| ConnectorError::invalid_config("kiwoom_token_body_serialize_failed"))?;
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    let http =
        NoRetry::new().map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
    let url = format!("{origin}{KIWOOM_OAUTH_TOKEN_PATH}");
    let mut response = match http.send(deadline, Method::POST, &url, headers, body).await {
        Ok(resp) => resp,
        Err(err) => {
            return Ok(Observed::Unknown {
                reason: classify_http_error(err),
            });
        }
    };
    let status = response.status();
    let raw_body = match read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await {
        Ok(bytes) => bytes,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    if status != StatusCode::OK {
        return Ok(Observed::Unknown {
            reason: format!("kiwoom_token_http_status_{}", status.as_u16()),
        });
    }
    Ok(parse_issued_token_body(&raw_body))
}

fn parse_issued_token_body(raw_body: &[u8]) -> Observed<KiwoomIssuedToken> {
    let obj = match parse_json_reject_duplicate_keys(raw_body) {
        Ok(map) => map,
        Err(reason) => return Observed::Unknown { reason },
    };
    if let Err(reason) = classify_read_return_code(&obj) {
        return Observed::Unknown { reason };
    }
    let Some(token) = obj
        .get("token")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return Observed::Unknown {
            reason: "kiwoom_token_response_missing_token".to_owned(),
        };
    };
    let Some(token_type) = obj
        .get("token_type")
        .and_then(Value::as_str)
        .filter(|s| s.eq_ignore_ascii_case("bearer"))
    else {
        return Observed::Unknown {
            reason: "kiwoom_token_response_invalid_token_type".to_owned(),
        };
    };
    let Some(expires_dt) = obj.get("expires_dt").and_then(Value::as_str) else {
        return Observed::Unknown {
            reason: "kiwoom_token_response_missing_expires_dt".to_owned(),
        };
    };
    if parse_kiwoom_expires_dt_unix_secs(expires_dt).is_err() {
        return Observed::Unknown {
            reason: "kiwoom_token_response_invalid_expires_dt".to_owned(),
        };
    }
    Observed::Known(KiwoomIssuedToken {
        token: Secret::new(token.to_owned()),
        token_type: token_type.to_owned(),
        expires_dt: expires_dt.to_owned(),
    })
}

/// Confirm a KR account against the provisioned mock bearer without issuing
/// another token. The account number never leaves the adapter in a response.
pub async fn verify_kiwoom_account(
    config: super::types::KiwoomConfig,
    expected: &str,
    now: UtcInstant,
    deadline: Deadline,
) -> Result<Observed<bool>, ConnectorError> {
    if expected.len() != 10
        || !expected.bytes().all(|b| b.is_ascii_digit())
        || config.credentials.expires_dt.is_none()
    {
        return Err(ConnectorError::invalid_config("kiwoom_invalid_binding"));
    }
    let client = super::http::KiwoomTransport::new(config)?;
    account_matches(&client, expected, now, deadline).await
}

/// Reads `ka00001` and compares. Kiwoom answers with ten digits, the last two being its own
/// product suffix, so an account known by its first eight digits also matches.
pub(crate) async fn account_matches(
    client: &super::http::KiwoomTransport,
    expected: &str,
    now: UtcInstant,
    deadline: Deadline,
) -> Result<Observed<bool>, ConnectorError> {
    let (obj, _) = match client
        .post_read_object(
            "/api/dostk/acnt",
            "ka00001",
            &json!({}),
            None,
            now,
            deadline,
        )
        .await
    {
        Ok(response) => response,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    match obj.get("acctNo").and_then(Value::as_str) {
        Some(number) if obj.get("return_code").and_then(Value::as_i64) == Some(0) => {
            let short = expected.len() == 8 && number.len() == 10 && number.starts_with(expected);
            Ok(Observed::Known(short || number == expected))
        }
        _ => Ok(Observed::Unknown {
            reason: "kiwoom_invalid_account_response".to_owned(),
        }),
    }
}
