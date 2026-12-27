//! NH OAuth2 token validation, 5-minute early expiry guard, and explicit loopback-only issuance.
use std::fmt;

use qb_http_client::{
    header::{HeaderMap, HeaderValue, CONTENT_TYPE},
    Method, NoRetry, StatusCode,
};
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed, Secret,
};

use crate::{
    adapters::nh::{
        auth_parse::{classify_non_ok_token_body, form_encode, parse_issued_token_body},
        env::{require_mock_env, NhBrand, NhEnv},
        mock_origin::validate_nh_token_issue_origin,
    },
    core::{
        classify_http_error, normalize_origin, read_body_bounded, ConnectorError,
        MAX_RESPONSE_BYTES,
    },
};

/// OAuth2 client-credentials token issuance path (`POST /oauth2/token`).
pub const NH_OAUTH_TOKEN_PATH: &str = "/oauth2/token";

/// Conservative early-expiry margin (5 minutes = 300s).
pub const NH_TOKEN_EXPIRY_MARGIN_SECS: i64 = 300;

/// Stored NH API credentials with redacted `Debug` output (zero secret leakage).
pub struct NhCredentials {
    pub app_key: Secret<String>,
    pub access_token: Secret<String>,
    pub token_type: String,
    pub expires_at: Option<UtcInstant>,
}

impl NhCredentials {
    pub fn new(app_key: Secret<String>, access_token: Secret<String>) -> Self {
        Self {
            app_key,
            access_token,
            token_type: "Bearer".to_owned(),
            expires_at: None,
        }
    }

    pub fn with_token_type(mut self, token_type: impl Into<String>) -> Self {
        self.token_type = token_type.into();
        self
    }

    pub fn with_expires_at(mut self, expires_at: UtcInstant) -> Self {
        self.expires_at = Some(expires_at);
        self
    }
}

impl fmt::Debug for NhCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NhCredentials")
            .field("app_key", &"[REDACTED]")
            .field("access_token", &"[REDACTED]")
            .field("token_type", &self.token_type)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Validated NH Bearer + `x-client-id` authorization material (zero automatic token re-issuance).
pub(crate) struct ValidatedNhAuth {
    app_key: Secret<String>,
    authorization: Secret<String>,
    expires_at: Option<UtcInstant>,
}

impl ValidatedNhAuth {
    pub(crate) fn from_credentials(creds: &NhCredentials) -> Result<Self, ConnectorError> {
        let app_key = creds.app_key.expose();
        if app_key.chars().any(char::is_control)
            || app_key.trim().is_empty()
            || app_key.trim() != app_key
        {
            return Err(ConnectorError::invalid_config("nh_invalid_app_key"));
        }
        HeaderValue::from_str(app_key)
            .map_err(|_| ConnectorError::invalid_config("nh_invalid_app_key_header"))?;
        if !creds.token_type.eq_ignore_ascii_case("bearer") {
            return Err(ConnectorError::invalid_config("nh_unsupported_token_type"));
        }
        let raw_token = creds.access_token.expose();
        if raw_token.chars().any(char::is_control)
            || raw_token.trim().is_empty()
            || raw_token.trim() != raw_token
        {
            return Err(ConnectorError::invalid_config("nh_invalid_access_token"));
        }
        let bearer = normalize_bearer_header(raw_token)?;
        HeaderValue::from_str(&bearer)
            .map_err(|_| ConnectorError::invalid_config("nh_invalid_token_header"))?;
        Ok(Self {
            app_key: Secret::new(app_key.to_owned()),
            authorization: Secret::new(bearer),
            expires_at: creds.expires_at,
        })
    }

    /// Rejects requests when `now >= expires_at - 300s` (5-minute early margin), 0 HTTP calls.
    pub(crate) fn check_not_expiring(&self, now: UtcInstant) -> Result<(), &'static str> {
        if let Some(expires_at) = self.expires_at {
            let cutoff = expires_at
                .utc()
                .unix_timestamp()
                .saturating_sub(NH_TOKEN_EXPIRY_MARGIN_SECS);
            if now.utc().unix_timestamp() >= cutoff {
                return Err("nh_token_expired_or_expiring");
            }
        }
        Ok(())
    }

    pub(crate) fn authorization_header(&self) -> Result<HeaderValue, &'static str> {
        HeaderValue::from_str(self.authorization.expose()).map_err(|_| "nh_invalid_access_token")
    }

    pub(crate) fn client_id_header(&self) -> Result<HeaderValue, &'static str> {
        HeaderValue::from_str(self.app_key.expose()).map_err(|_| "nh_invalid_app_key")
    }
}

fn normalize_bearer_header(raw_token: &str) -> Result<String, ConnectorError> {
    if raw_token.chars().any(char::is_control) {
        return Err(ConnectorError::invalid_config("nh_invalid_access_token"));
    }
    let mut parts = raw_token.splitn(2, ' ');
    let first = parts.next().unwrap_or("");
    let rest = parts.next();
    if first.eq_ignore_ascii_case("bearer") {
        let Some(token_part) = rest.map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(ConnectorError::invalid_config("nh_invalid_access_token"));
        };
        Ok(format!("Bearer {token_part}"))
    } else {
        Ok(format!("Bearer {raw_token}"))
    }
}

/// Explicit NH OAuth2 token issuance request (`NhEnv::Mock` + loopback-only host).
pub struct NhTokenIssueRequest {
    pub env: NhEnv,
    pub brand: NhBrand,
    pub base_url: String,
    pub app_key: Secret<String>,
    pub app_secret: Secret<String>,
    /// Explicit opt-in to issue tokens at the brand's official `api` origin (mock accounts only).
    pub allow_official_mock_server: bool,
}

impl NhTokenIssueRequest {
    pub fn mock(
        base_url: impl Into<String>,
        app_key: Secret<String>,
        app_secret: Secret<String>,
    ) -> Self {
        Self {
            env: NhEnv::Mock,
            brand: NhBrand::NhPlug,
            base_url: base_url.into(),
            app_key,
            app_secret,
            allow_official_mock_server: false,
        }
    }

    pub fn with_env(mut self, env: NhEnv) -> Self {
        self.env = env;
        self
    }

    pub fn with_brand(mut self, brand: NhBrand) -> Self {
        self.brand = brand;
        self
    }

    /// Opts in to the official NH token origin for `NhEnv::Mock`; default `false`.
    pub fn with_allow_official_mock_server(mut self, allow: bool) -> Self {
        self.allow_official_mock_server = allow;
        self
    }
}

impl fmt::Debug for NhTokenIssueRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NhTokenIssueRequest")
            .field("env", &self.env)
            .field("brand", &self.brand)
            .field("base_url", &self.base_url)
            .field("app_key", &"[REDACTED]")
            .field("app_secret", &"[REDACTED]")
            .field(
                "allow_official_mock_server",
                &self.allow_official_mock_server,
            )
            .finish()
    }
}

/// Issued NH OAuth2 Bearer token returned by [`issue_nh_token`].
pub struct NhIssuedToken {
    pub access_token: Secret<String>,
    pub token_type: String,
    pub expires_in_secs: u64,
    pub expires_at: UtcInstant,
}

impl NhIssuedToken {
    pub fn into_credentials(self, app_key: Secret<String>) -> NhCredentials {
        NhCredentials {
            app_key,
            access_token: self.access_token,
            token_type: self.token_type,
            expires_at: Some(self.expires_at),
        }
    }
}

impl fmt::Debug for NhIssuedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NhIssuedToken")
            .field("access_token", &"[REDACTED]")
            .field("token_type", &self.token_type)
            .field("expires_in_secs", &self.expires_in_secs)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

/// Explicitly issues an NH OAuth2 token via `POST /oauth2/token` (`application/x-www-form-urlencoded`).
///
/// Layer 4 guard: blocked on `NhEnv::Prod` and any non-loopback host (`0` HTTP calls); zero retries.
pub async fn issue_nh_token<C: Clock + ?Sized>(
    request: &NhTokenIssueRequest,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<NhIssuedToken>, ConnectorError> {
    require_mock_env(request.env)?;
    let origin = normalize_origin(&request.base_url, NH_OAUTH_TOKEN_PATH)?;
    validate_nh_token_issue_origin(
        request.env,
        request.brand,
        &origin,
        request.allow_official_mock_server,
    )?;
    request_nh_token(
        &origin,
        &request.app_key,
        &request.app_secret,
        clock,
        deadline,
    )
    .await
}

/// The token exchange itself. The caller has already pinned `origin`.
pub(crate) async fn request_nh_token<C: Clock + ?Sized>(
    origin: &str,
    app_key: &Secret<String>,
    app_secret: &Secret<String>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<NhIssuedToken>, ConnectorError> {
    let app_key = app_key.expose();
    let app_secret = app_secret.expose();
    if app_key.chars().any(char::is_control)
        || app_key.trim().is_empty()
        || app_key.trim() != app_key
    {
        return Err(ConnectorError::invalid_config("nh_invalid_app_key"));
    }
    if app_secret.chars().any(char::is_control)
        || app_secret.trim().is_empty()
        || app_secret.trim() != app_secret
    {
        return Err(ConnectorError::invalid_config("nh_invalid_app_secret"));
    }
    let body = format!(
        "appkey={}&appsecretkey={}&grant_type=client_credentials&scope=oob",
        form_encode(app_key),
        form_encode(app_secret)
    )
    .into_bytes();
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    let http =
        NoRetry::new().map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
    let url = format!("{origin}{NH_OAUTH_TOKEN_PATH}");
    let mut response = match http.send(deadline, Method::POST, &url, headers, body).await {
        Ok(resp) => resp,
        Err(err) => {
            return Ok(Observed::Unknown {
                reason: classify_http_error(err),
            })
        }
    };
    let status = response.status();
    let raw_body = match read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await {
        Ok(bytes) => bytes,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    if status.is_redirection() {
        return Ok(Observed::Unknown {
            reason: "nh_redirect_refused".to_owned(),
        });
    }
    if status != StatusCode::OK {
        return Ok(Observed::Unknown {
            reason: classify_non_ok_token_body(status.as_u16(), &raw_body),
        });
    }
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    Ok(parse_issued_token_body(&raw_body, now))
}
