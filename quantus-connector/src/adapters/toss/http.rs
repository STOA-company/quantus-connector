//! Toss Securities `NoRetry` HTTP transport, redacted credentials, headers, and scope guards.
use std::fmt;

use qb_http_client::{
    header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE},
    Method, NoRetry, StatusCode,
};
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Secret,
};
use serde_json::Value;

use crate::{
    adapters::toss::{
        env::{
            reject_toss_live_mode, reject_toss_prod_env, require_allowed_toss_read_origin,
            toss_validate_account_seq, validate_toss_market_locks, TossEnv,
        },
        errors::unwrap_toss_ok_result,
        TossConfig,
    },
    core::{
        classify_http_error, is_clean_text, normalize_origin, read_body_bounded, ConnectorError,
        Mode, Product, Scope, Venue, MAX_RESPONSE_BYTES,
    },
};

const SAMPLE_TOSS_PATH: &str = "/api/v1/holdings";
const ACCOUNT_HEADER: HeaderName = HeaderName::from_static("x-tossinvest-account");

/// Redacted Toss Securities Bearer token credentials.
pub struct TossCredentials {
    pub access_token: Secret<String>,
}

impl TossCredentials {
    pub fn new(access_token: Secret<String>) -> Self {
        Self { access_token }
    }
}

impl fmt::Debug for TossCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TossCredentials")
            .field("access_token", &"[REDACTED]")
            .finish()
    }
}

pub(crate) struct RawTossHttpResponse {
    pub(crate) status: StatusCode,
    pub(crate) body: Vec<u8>,
}

/// One-shot (`NoRetry`) Toss Securities HTTP transport with strict Prod/Live blocking.
pub(crate) struct TossTransport {
    pub(crate) env: TossEnv,
    pub(crate) origin: String,
    credentials: TossCredentials,
    pub(crate) account_seq: u64,
    pub(crate) allow_us_pilot: bool,
    pub(crate) allow_us_fractional: bool,
    pub(crate) dry_run: bool,
    allow_approved_external_read_hosts: bool,
    http: NoRetry,
}

impl fmt::Debug for TossTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TossTransport")
            .field("env", &self.env)
            .field("origin", &self.origin)
            .field("account_seq", &self.account_seq)
            .field("allow_us_pilot", &self.allow_us_pilot)
            .field("allow_us_fractional", &self.allow_us_fractional)
            .field("dry_run", &self.dry_run)
            .field(
                "allow_approved_external_read_hosts",
                &self.allow_approved_external_read_hosts,
            )
            .finish()
    }
}

struct TossRawRequest<'a> {
    mode: Mode,
    method: Method,
    url: &'a str,
    headers: HeaderMap,
    body: Vec<u8>,
    deadline: Deadline,
}

impl TossTransport {
    /// Strict mock/loopback transport constructor used by guarded write clients (`TossOrderClient`).
    pub(crate) fn new(config: TossConfig) -> Result<Self, ConnectorError> {
        Self::build(config, false)
    }

    /// Read-only transport constructor honoring `config.allow_approved_external_read_hosts` under `Mock`.
    pub(crate) fn new_for_read_only(config: TossConfig) -> Result<Self, ConnectorError> {
        let allow_external = config.allow_approved_external_read_hosts;
        Self::build(config, allow_external)
    }

    fn build(
        config: TossConfig,
        allow_approved_external_read_hosts: bool,
    ) -> Result<Self, ConnectorError> {
        // Layer 1: block TossEnv::Prod at HTTP client creation.
        reject_toss_prod_env(config.env)?;
        let account_seq = toss_validate_account_seq(config.account_seq)?;
        validate_bearer_token(&config.credentials)?;
        let origin = normalize_origin(&config.base_url, SAMPLE_TOSS_PATH)?;
        require_allowed_toss_read_origin(&origin, allow_approved_external_read_hosts)?;
        let http = NoRetry::new()
            .map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
        Ok(Self {
            env: config.env,
            origin,
            credentials: config.credentials,
            account_seq,
            allow_us_pilot: config.allow_us_pilot,
            allow_us_fractional: config.allow_us_fractional,
            dry_run: config.dry_run,
            allow_approved_external_read_hosts,
            http,
        })
    }

    pub(crate) async fn get_json<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        path: &str,
        params: &[(&str, &str)],
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<(Value, UtcInstant), String>, ConnectorError> {
        reject_toss_live_mode(mode, self.env)?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let query = encode_query_string(params);
        let target = format_target(path, &query);
        if !NoRetry::preserves_target(&self.origin, &target) {
            return Err(ConnectorError::invalid_config("invalid_toss_target"));
        }
        let headers = self.build_headers()?;
        let url = format!("{}{target}", self.origin);
        let req = TossRawRequest {
            mode,
            method: Method::GET,
            url: &url,
            headers,
            body: Vec::new(),
            deadline,
        };
        let resp = match self
            .send_raw(req, self.allow_approved_external_read_hosts)
            .await?
        {
            Ok(resp) => resp,
            Err(reason) => return Ok(Err(reason)),
        };
        match unwrap_toss_ok_result(resp.status, &resp.body, false) {
            Ok(val) => Ok(Ok((val, observed_at))),
            Err(reason) => Ok(Err(reason)),
        }
    }

    /// Transmits a single `NoRetry` POST without token refresh or automatic replay (mock hosts only).
    pub(crate) async fn post_raw(
        &self,
        mode: Mode,
        path: &str,
        raw_json_body: Option<String>,
        deadline: Deadline,
    ) -> Result<Result<RawTossHttpResponse, String>, ConnectorError> {
        reject_toss_live_mode(mode, self.env)?;
        if !NoRetry::preserves_target(&self.origin, path) {
            return Err(ConnectorError::invalid_config("invalid_toss_target"));
        }
        let headers = self.build_headers()?;
        let url = format!("{}{path}", self.origin);
        let body = raw_json_body.map(String::into_bytes).unwrap_or_default();
        let req = TossRawRequest {
            mode,
            method: Method::POST,
            url: &url,
            headers,
            body,
            deadline,
        };
        self.send_raw(req, false).await
    }

    async fn send_raw(
        &self,
        req: TossRawRequest<'_>,
        allow_external_read: bool,
    ) -> Result<Result<RawTossHttpResponse, String>, ConnectorError> {
        // Layer 2: block TossEnv::Prod, Mode::Live, and non-allowlisted origins before wire send.
        reject_toss_live_mode(req.mode, self.env)?;
        require_allowed_toss_read_origin(&self.origin, allow_external_read)?;
        let mut response = match self
            .http
            .send(req.deadline, req.method, req.url, req.headers, req.body)
            .await
        {
            Ok(resp) => resp,
            Err(err) => return Ok(Err(classify_http_error(err))),
        };
        let status = response.status();
        let raw_body = match read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await {
            Ok(bytes) => bytes,
            Err(reason) => return Ok(Err(reason)),
        };
        Ok(Ok(RawTossHttpResponse {
            status,
            body: raw_body,
        }))
    }

    fn build_headers(&self) -> Result<HeaderMap, ConnectorError> {
        let mut headers = HeaderMap::new();
        let bearer = format!("Bearer {}", self.credentials.access_token.expose());
        let auth_val = HeaderValue::from_str(&bearer)
            .map_err(|_| ConnectorError::invalid_config("toss_invalid_bearer_token"))?;
        let acct_val = HeaderValue::from_str(&self.account_seq.to_string())
            .map_err(|_| ConnectorError::invalid_config("toss_invalid_account_seq"))?;
        headers.insert(AUTHORIZATION, auth_val);
        headers.insert(ACCOUNT_HEADER, acct_val);
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        Ok(headers)
    }
}

/// Validates a Toss read-only [`Scope`] against venue, non-live mode, US pilot lock, and product.
pub(crate) fn validate_toss_read_scope(
    scope: &Scope,
    env: TossEnv,
    allow_us_pilot: bool,
) -> Result<(), ConnectorError> {
    // Layer 5 (read side): reject Mode::Live or TossEnv::Prod at scope inspection.
    reject_toss_live_mode(scope.mode, env)?;
    if scope.venue != Venue::Toss {
        return Err(ConnectorError::unsupported("venue_mismatch"));
    }
    validate_toss_market_locks(scope.market, allow_us_pilot)?;
    if scope.product != Product::Spot {
        return Err(ConnectorError::unsupported("unsupported_toss_product"));
    }
    if !is_clean_text(&scope.account_ref) {
        return Err(ConnectorError::invalid_config("invalid_toss_account_ref"));
    }
    Ok(())
}

fn validate_bearer_token(creds: &TossCredentials) -> Result<(), ConnectorError> {
    let token = creds.access_token.expose();
    if token.is_empty()
        || token.trim() != token
        || token.len() > 4096
        || token.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(ConnectorError::invalid_config("toss_invalid_bearer_token"));
    }
    HeaderValue::from_str(&format!("Bearer {token}"))
        .map(|_| ())
        .map_err(|_| ConnectorError::invalid_config("toss_invalid_bearer_token"))
}

pub(crate) fn encode_query_string(params: &[(&str, &str)]) -> String {
    let mut query = String::new();
    for (idx, (key, val)) in params.iter().enumerate() {
        if idx > 0 {
            query.push('&');
        }
        query.push_str(&percent_encode_component(key));
        query.push('=');
        query.push_str(&percent_encode_component(val));
    }
    query
}

fn format_target(path: &str, query: &str) -> String {
    if query.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{query}")
    }
}

fn percent_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(*byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(*byte));
        } else {
            out.push('%');
            out.push_str(&hex::encode_upper([*byte]));
        }
    }
    out
}
