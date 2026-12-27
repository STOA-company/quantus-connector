//! GRVT HTTP allowlist boundary, money-movement path blocker, and redacted session transport.
use std::{fmt, sync::Mutex};

use qb_http_client::{
    header::{HeaderMap, HeaderValue, CONTENT_TYPE, COOKIE},
    Method, NoRetry,
};
use qb_types::{time::Deadline, Secret};
use serde_json::{Map, Value};

use crate::{
    adapters::grvt::{
        env::GrvtEnv,
        errors::GrvtApiError,
        http_json::{check_status_and_parse_json, extract_session, GrvtSession, ACCOUNT_ID_HEADER},
    },
    core::{
        classify_http_error, normalize_origin, read_body_bounded, ConnectorError,
        MAX_RESPONSE_BYTES,
    },
};

pub const GRVT_EDGE_PATHS: &[&str] = &[
    "/auth/api_key/login",
    "/auth/wallet/login",
    "/auth/builder/authorize",
];

pub const GRVT_TRADES_PATHS: &[&str] = &[
    "/full/v1/create_order",
    "/full/v2/bulk_orders",
    "/full/v1/cancel_order",
    "/full/v1/cancel_all_orders",
    "/full/v1/order",
    "/full/v1/open_orders",
    "/full/v1/positions",
    "/full/v1/account_summary",
    "/full/v1/funding_account_summary",
    "/full/v1/get_sub_accounts",
    "/full/v1/get_all_initial_leverage",
    "/full/v1/set_initial_leverage",
    "/full/v1/fill_history",
    "/full/v1/get_authorized_builders",
];

pub const GRVT_MARKET_DATA_PATHS: &[&str] = &[
    "/full/v1/instrument",
    "/full/v1/all_instruments",
    "/full/v1/ticker",
];

pub const GRVT_FORBIDDEN_PATH_WORDS: &[&str] = &[
    "withdraw", "transfer", "vault", "deposit", "derisk", "bridge",
];

/// Logical host category for an allowlisted GRVT HTTP path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrvtEndpointKind {
    Edge,
    Trades,
    MarketData,
}

/// Optional loopback/test origin overrides for GRVT's three endpoint surfaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtEndpointOverrides {
    pub edge: String,
    pub trades: String,
    pub market_data: String,
}

impl GrvtEndpointOverrides {
    pub fn single(origin: impl Into<String>) -> Self {
        let base = origin.into();
        Self {
            edge: base.clone(),
            trades: base.clone(),
            market_data: base,
        }
    }

    pub fn new(
        edge: impl Into<String>,
        trades: impl Into<String>,
        market_data: impl Into<String>,
    ) -> Self {
        Self {
            edge: edge.into(),
            trades: trades.into(),
            market_data: market_data.into(),
        }
    }

    pub(crate) fn normalize(&self) -> Result<Self, ConnectorError> {
        Ok(Self {
            edge: normalize_origin(&self.edge, "/auth/api_key/login")?,
            trades: normalize_origin(&self.trades, "/full/v1/order")?,
            market_data: normalize_origin(&self.market_data, "/full/v1/ticker")?,
        })
    }
}

/// Transport, allowlist, JSON, or classified GRVT API error (never contains secrets or raw `message`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrvtHttpError {
    ForbiddenPath,
    ForbiddenHost,
    InvalidTarget,
    SessionMissing,
    Transport(String),
    InvalidJson(&'static str),
    Api(GrvtApiError),
}

impl fmt::Display for GrvtHttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ForbiddenPath => f.write_str("grvt_forbidden_path"),
            Self::ForbiddenHost => f.write_str("grvt_forbidden_host"),
            Self::InvalidTarget => f.write_str("grvt_invalid_target"),
            Self::SessionMissing => f.write_str("grvt_session_missing"),
            Self::Transport(reason) => write!(f, "grvt_transport:{reason}"),
            Self::InvalidJson(reason) => write!(f, "grvt_json:{reason}"),
            Self::Api(api) => write!(f, "{api}"),
        }
    }
}

impl std::error::Error for GrvtHttpError {}

/// Validates `path` against forbidden money-movement keywords and the exact GRVT allowlist.
pub fn grvt_validate_path(path: &str) -> Result<GrvtEndpointKind, GrvtHttpError> {
    let lower = path.to_ascii_lowercase();
    if GRVT_FORBIDDEN_PATH_WORDS
        .iter()
        .any(|word| lower.contains(word))
    {
        return Err(GrvtHttpError::ForbiddenPath);
    }
    if GRVT_EDGE_PATHS.contains(&path) {
        return Ok(GrvtEndpointKind::Edge);
    }
    if GRVT_TRADES_PATHS.contains(&path) {
        return Ok(GrvtEndpointKind::Trades);
    }
    if GRVT_MARKET_DATA_PATHS.contains(&path) {
        return Ok(GrvtEndpointKind::MarketData);
    }
    Err(GrvtHttpError::ForbiddenPath)
}

/// Validates that an origin's hostname belongs to `env` when using canonical GRVT endpoints.
pub fn grvt_validate_origin_host(env: GrvtEnv, origin: &str) -> Result<(), GrvtHttpError> {
    let Some(rest) = origin.strip_prefix("https://") else {
        return Err(GrvtHttpError::ForbiddenHost);
    };
    let host = rest.split('/').next().unwrap_or_default();
    if host.is_empty() || !env.allows_host(host) {
        return Err(GrvtHttpError::ForbiddenHost);
    }
    Ok(())
}

pub(crate) use crate::adapters::grvt::http_json::is_grvt_loopback_origin;

fn validate_override_origins(norm: &GrvtEndpointOverrides) -> Result<(), ConnectorError> {
    for origin in [&norm.edge, &norm.trades, &norm.market_data] {
        if !is_grvt_loopback_origin(origin) {
            return Err(ConnectorError::invalid_config("grvt_forbidden_host"));
        }
    }
    Ok(())
}

/// Single-attempt (`NoRetry`) GRVT HTTP client with allowlist enforcement and redacted session.
pub(crate) struct GrvtHttpClient {
    env: GrvtEnv,
    edge_origin: String,
    trades_origin: String,
    market_data_origin: String,
    enforce_env_host: bool,
    http: NoRetry,
    session: Mutex<Option<GrvtSession>>,
}

impl fmt::Debug for GrvtHttpClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let logged_in = self.session.lock().is_ok_and(|g| g.is_some());
        f.debug_struct("GrvtHttpClient")
            .field("env", &self.env)
            .field("logged_in", &logged_in)
            .finish()
    }
}

impl GrvtHttpClient {
    pub(crate) fn new(
        env: GrvtEnv,
        overrides: Option<&GrvtEndpointOverrides>,
    ) -> Result<Self, ConnectorError> {
        if env != GrvtEnv::Testnet {
            return Err(ConnectorError::invalid_config("grvt_prod_env_forbidden"));
        }
        let (edge_origin, trades_origin, market_data_origin, enforce_env_host) = match overrides {
            Some(ov) => {
                let norm = ov.normalize()?;
                validate_override_origins(&norm)?;
                (norm.edge, norm.trades, norm.market_data, false)
            }
            None => (
                env.edge_origin().to_owned(),
                env.trades_origin().to_owned(),
                env.market_data_origin().to_owned(),
                true,
            ),
        };
        let http = NoRetry::new()
            .map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
        Ok(Self {
            env,
            edge_origin,
            trades_origin,
            market_data_origin,
            enforce_env_host,
            http,
            session: Mutex::new(None),
        })
    }

    pub(crate) fn env(&self) -> GrvtEnv {
        self.env
    }

    pub(crate) fn drop_session(&self) {
        if let Ok(mut guard) = self.session.lock() {
            *guard = None;
        }
    }

    pub(crate) fn is_logged_in(&self) -> bool {
        self.session.lock().is_ok_and(|guard| guard.is_some())
    }

    pub(crate) async fn ensure_api_key_session(
        &self,
        api_key: &Secret<String>,
        deadline: Deadline,
    ) -> Result<(), GrvtHttpError> {
        if self.is_logged_in() {
            return Ok(());
        }
        self.login_api_key(api_key, deadline).await
    }

    pub(crate) async fn login_api_key(
        &self,
        api_key: &Secret<String>,
        deadline: Deadline,
    ) -> Result<(), GrvtHttpError> {
        self.validate_all_origins()?;
        let mut obj = Map::new();
        obj.insert(
            "api_key".to_owned(),
            Value::String(api_key.expose().clone()),
        );
        let body = serde_json::to_vec(&Value::Object(obj))
            .map_err(|_| GrvtHttpError::InvalidJson("serialize_failed"))?;
        let (status, headers, raw) = self
            .send_raw("/auth/api_key/login", body, AuthMode::Login, deadline)
            .await?;
        drop(check_status_and_parse_json(status, &headers, &raw, false)?);
        self.store_session(extract_session(&headers)?);
        Ok(())
    }

    pub(crate) async fn wallet_login(
        &self,
        payload: &Value,
        deadline: Deadline,
    ) -> Result<Value, GrvtHttpError> {
        self.validate_all_origins()?;
        let body = serde_json::to_vec(payload)
            .map_err(|_| GrvtHttpError::InvalidJson("serialize_failed"))?;
        let (status, headers, raw) = self
            .send_raw("/auth/wallet/login", body, AuthMode::Login, deadline)
            .await?;
        let json = check_status_and_parse_json(status, &headers, &raw, true)?;
        self.store_session(extract_session(&headers)?);
        Ok(json)
    }

    pub(crate) async fn post_public(
        &self,
        path: &str,
        payload: &Value,
        deadline: Deadline,
    ) -> Result<Value, GrvtHttpError> {
        let body = serde_json::to_vec(payload)
            .map_err(|_| GrvtHttpError::InvalidJson("serialize_failed"))?;
        self.post_bytes(path, body, AuthMode::Public, deadline)
            .await
    }

    pub(crate) async fn post_authed(
        &self,
        path: &str,
        payload: &Value,
        deadline: Deadline,
    ) -> Result<Value, GrvtHttpError> {
        let body = serde_json::to_vec(payload)
            .map_err(|_| GrvtHttpError::InvalidJson("serialize_failed"))?;
        self.post_bytes(path, body, AuthMode::Session, deadline)
            .await
    }

    pub(crate) async fn post_authed_raw(
        &self,
        path: &str,
        raw_body: Vec<u8>,
        deadline: Deadline,
    ) -> Result<Value, GrvtHttpError> {
        self.post_bytes(path, raw_body, AuthMode::Session, deadline)
            .await
    }

    async fn post_bytes(
        &self,
        path: &str,
        body: Vec<u8>,
        auth: AuthMode,
        deadline: Deadline,
    ) -> Result<Value, GrvtHttpError> {
        let (status, headers, raw) = self.send_raw(path, body, auth, deadline).await?;
        let reply = check_status_and_parse_json(status, &headers, &raw, true);
        let expired = reply.as_ref().is_err_and(GrvtHttpError::is_expired_session);
        if expired && matches!(auth, AuthMode::Session) {
            self.drop_session();
        }
        reply
    }

    async fn send_raw(
        &self,
        path: &str,
        body: Vec<u8>,
        auth: AuthMode,
        deadline: Deadline,
    ) -> Result<(u16, HeaderMap, Vec<u8>), GrvtHttpError> {
        if self.env != GrvtEnv::Testnet {
            return Err(GrvtHttpError::ForbiddenHost);
        }
        let kind = grvt_validate_path(path)?;
        let origin = self.origin_for(kind);
        self.validate_origin(origin)?;
        if !NoRetry::preserves_target(origin, path) {
            return Err(GrvtHttpError::InvalidTarget);
        }
        let headers = self.build_headers(auth)?;
        let url = format!("{origin}{path}");
        let mut response = self
            .http
            .send(deadline, Method::POST, &url, headers, body)
            .await
            .map_err(|err| GrvtHttpError::Transport(classify_http_error(err)))?;
        let status = response.status().as_u16();
        let resp_headers = response.headers().clone();
        let raw_body = read_body_bounded(&mut response, MAX_RESPONSE_BYTES)
            .await
            .map_err(GrvtHttpError::Transport)?;
        Ok((status, resp_headers, raw_body))
    }

    fn validate_all_origins(&self) -> Result<(), GrvtHttpError> {
        for origin in [
            &self.edge_origin,
            &self.trades_origin,
            &self.market_data_origin,
        ] {
            self.validate_origin(origin)?;
        }
        Ok(())
    }

    fn validate_origin(&self, origin: &str) -> Result<(), GrvtHttpError> {
        if self.enforce_env_host {
            grvt_validate_origin_host(self.env, origin)
        } else if is_grvt_loopback_origin(origin) {
            Ok(())
        } else {
            Err(GrvtHttpError::ForbiddenHost)
        }
    }

    fn origin_for(&self, kind: GrvtEndpointKind) -> &str {
        match kind {
            GrvtEndpointKind::Edge => &self.edge_origin,
            GrvtEndpointKind::Trades => &self.trades_origin,
            GrvtEndpointKind::MarketData => &self.market_data_origin,
        }
    }

    fn build_headers(&self, auth: AuthMode) -> Result<HeaderMap, GrvtHttpError> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        match auth {
            AuthMode::Public => Ok(headers),
            AuthMode::Login => {
                headers.insert(COOKIE, HeaderValue::from_static("rm=true;"));
                Ok(headers)
            }
            AuthMode::Session => {
                let (cookie_val, account_val) = self.snapshot_session_headers()?;
                headers.insert(COOKIE, cookie_val);
                headers.insert(ACCOUNT_ID_HEADER, account_val);
                Ok(headers)
            }
        }
    }

    fn snapshot_session_headers(&self) -> Result<(HeaderValue, HeaderValue), GrvtHttpError> {
        let guard = self
            .session
            .lock()
            .map_err(|_| GrvtHttpError::SessionMissing)?;
        let session = guard.as_ref().ok_or(GrvtHttpError::SessionMissing)?;
        let cookie = HeaderValue::from_str(session.cookie.expose())
            .map_err(|_| GrvtHttpError::SessionMissing)?;
        let account = HeaderValue::from_str(session.account_id.expose())
            .map_err(|_| GrvtHttpError::SessionMissing)?;
        Ok((cookie, account))
    }

    fn store_session(&self, session: GrvtSession) {
        if let Ok(mut guard) = self.session.lock() {
            *guard = Some(session);
        }
    }
}

#[derive(Clone, Copy)]
enum AuthMode {
    Public,
    Login,
    Session,
}
