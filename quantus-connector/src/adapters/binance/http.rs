//! Binance `NoRetry` HTTP transport enforcing Layers 1 & 2 prod/host blocking and exact-wire HMAC signing.
use qb_http_client::{header::HeaderMap, Method, NoRetry, StatusCode};
use qb_types::time::{Clock, Deadline, UtcInstant};
use serde_json::Value;

use crate::{
    adapters::binance::{
        auth::{
            build_api_key_headers, build_signed_query, encode_query_string, format_target,
            unix_millis, validate_credentials, validate_recv_window_ms, BinanceCredentials,
        },
        env::{
            binance_validate_mock_origin, binance_validate_read_origin, reject_live_mode,
            require_mock_env, require_read_origins, BinanceEnv,
        },
        errors::{parse_binance_read_json, unknown_wire_error, BinanceErrorKind, BinanceWireError},
        BinanceConfig,
    },
    core::{
        classify_http_error, normalize_origin, read_body_bounded, ConnectorError, Mode, Product,
        MAX_RESPONSE_BYTES,
    },
};

const SPOT_SAMPLE_PATH: &str = "/api/v3/account";
const LINEAR_SAMPLE_PATH: &str = "/fapi/v2/balance";

pub(crate) struct RawBinanceHttpResponse {
    pub(crate) status: StatusCode,
    pub(crate) body: Vec<u8>,
}

pub(crate) struct BinanceTransport {
    pub(crate) env: BinanceEnv,
    pub(crate) spot_origin: Option<String>,
    pub(crate) linear_origin: Option<String>,
    credentials: BinanceCredentials,
    pub(crate) recv_window_ms: u64,
    pub(crate) max_pages: usize,
    allow_approved_external_read_hosts: bool,
    http: NoRetry,
}

impl BinanceTransport {
    /// Layer 1 guard for write clients: unconditionally blocks `Prod` and any non-mock hosts.
    pub(crate) fn new(config: BinanceConfig) -> Result<Self, ConnectorError> {
        Self::build(config, false)
    }

    /// Layer 1 guard for read-only adapters: honors explicit pinned external HTTPS host opt-in.
    pub(crate) fn new_for_read_only(config: BinanceConfig) -> Result<Self, ConnectorError> {
        let allow_external = config.allow_approved_external_read_hosts;
        Self::build(config, allow_external)
    }

    fn build(
        config: BinanceConfig,
        allow_approved_external_read_hosts: bool,
    ) -> Result<Self, ConnectorError> {
        require_mock_env(config.env)?;
        validate_credentials(&config.credentials)?;
        validate_recv_window_ms(config.recv_window_ms)?;
        if config.max_pages == 0 {
            return Err(ConnectorError::invalid_config("invalid_binance_max_pages"));
        }
        require_read_origins(
            config.spot_base_url.as_deref(),
            config.linear_base_url.as_deref(),
            allow_approved_external_read_hosts,
        )?;
        let spot_origin = match config.spot_base_url {
            Some(url) => Some(normalize_origin(&url, SPOT_SAMPLE_PATH)?),
            None => None,
        };
        let linear_origin = match config.linear_base_url {
            Some(url) => Some(normalize_origin(&url, LINEAR_SAMPLE_PATH)?),
            None => None,
        };
        require_read_origins(
            spot_origin.as_deref(),
            linear_origin.as_deref(),
            allow_approved_external_read_hosts,
        )?;
        let http = NoRetry::new()
            .map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
        Ok(Self {
            env: config.env,
            spot_origin,
            linear_origin,
            credentials: config.credentials,
            recv_window_ms: config.recv_window_ms,
            max_pages: config.max_pages,
            allow_approved_external_read_hosts,
            http,
        })
    }

    pub(crate) fn resolve_origin(&self, product: Product) -> Result<&str, ConnectorError> {
        match product {
            Product::Spot => self
                .spot_origin
                .as_deref()
                .ok_or_else(|| ConnectorError::unsupported("binance_spot_not_configured")),
            Product::Linear => self
                .linear_origin
                .as_deref()
                .ok_or_else(|| ConnectorError::unsupported("binance_linear_not_configured")),
            Product::Future | Product::Option => {
                Err(ConnectorError::unsupported("unsupported_binance_product"))
            }
        }
    }

    /// Sends one public unsigned `GET` request (Layer 2 check enforces Mock env, non-Live mode, Mock host).
    pub(crate) async fn send_public<C: Clock + ?Sized>(
        &self,
        product: Product,
        mode: Mode,
        path: &str,
        params: &[(&str, &str)],
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<(Value, UtcInstant), BinanceWireError>, ConnectorError> {
        let origin = self.guard_pre_send(product, mode)?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let query = encode_query_string(params);
        let target = format_target(path, &query);
        if !NoRetry::preserves_target(origin, &target) {
            return Err(ConnectorError::invalid_config("invalid_binance_target"));
        }
        let url = format!("{origin}{target}");
        let resp = match self
            .send_raw(Method::GET, &url, HeaderMap::new(), deadline)
            .await
        {
            Ok(resp) => resp,
            Err(err) => return Ok(Err(err)),
        };
        match parse_binance_read_json(resp.status, &resp.body) {
            Ok(payload) => Ok(Ok((payload, observed_at))),
            Err(err) => Ok(Err(err)),
        }
    }

    /// Sends one signed `GET` request for read-only endpoints over `NoRetry`.
    pub(crate) async fn send_signed<C: Clock + ?Sized>(
        &self,
        product: Product,
        mode: Mode,
        path: &str,
        params: &[(&str, &str)],
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<(Value, UtcInstant), BinanceWireError>, ConnectorError> {
        let origin = self.guard_pre_send(product, mode)?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let resp = match self
            .send_signed_raw_inner(origin, Method::GET, path, params, observed_at, deadline)
            .await?
        {
            Ok(resp) => resp,
            Err(err) => return Ok(Err(err)),
        };
        match parse_binance_read_json(resp.status, &resp.body) {
            Ok(payload) => Ok(Ok((payload, observed_at))),
            Err(err) => Ok(Err(err)),
        }
    }

    /// Sends one signed `POST` or `DELETE` request verbatim over `NoRetry`, returning raw status + body.
    pub(crate) async fn send_signed_write_raw<C: Clock + ?Sized>(
        &self,
        scope: &crate::core::Scope,
        method: Method,
        path: &str,
        params: &[(&str, &str)],
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<RawBinanceHttpResponse, BinanceWireError>, ConnectorError> {
        let origin = self.guard_write_pre_send(scope.product, scope.mode)?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        self.send_signed_raw_inner(origin, method, path, params, observed_at, deadline)
            .await
    }

    /// Layer 2 pre-send read guard: re-verifies Mock env, non-Live mode, and read host allowlist.
    fn guard_pre_send(&self, product: Product, mode: Mode) -> Result<&str, ConnectorError> {
        require_mock_env(self.env)?;
        reject_live_mode(mode)?;
        let origin = self.resolve_origin(product)?;
        binance_validate_read_origin(origin, self.allow_approved_external_read_hosts)?;
        Ok(origin)
    }

    /// Layer 2 pre-send write guard: strictly enforces Mock-only host allowlist before write I/O.
    fn guard_write_pre_send(&self, product: Product, mode: Mode) -> Result<&str, ConnectorError> {
        require_mock_env(self.env)?;
        reject_live_mode(mode)?;
        let origin = self.resolve_origin(product)?;
        binance_validate_mock_origin(origin)?;
        Ok(origin)
    }

    async fn send_signed_raw_inner(
        &self,
        origin: &str,
        method: Method,
        path: &str,
        params: &[(&str, &str)],
        observed_at: UtcInstant,
        deadline: Deadline,
    ) -> Result<Result<RawBinanceHttpResponse, BinanceWireError>, ConnectorError> {
        let timestamp_ms = unix_millis(observed_at)?;
        let signed_query = build_signed_query(
            params,
            timestamp_ms,
            self.recv_window_ms,
            &self.credentials.secret,
        )?;
        let target = format_target(path, &signed_query);
        if !NoRetry::preserves_target(origin, &target) {
            return Err(ConnectorError::invalid_config("invalid_binance_target"));
        }
        let headers = build_api_key_headers(&self.credentials)?;
        let url = format!("{origin}{target}");
        Ok(self.send_raw(method, &url, headers, deadline).await)
    }

    async fn send_raw(
        &self,
        method: Method,
        url: &str,
        headers: HeaderMap,
        deadline: Deadline,
    ) -> Result<RawBinanceHttpResponse, BinanceWireError> {
        let mut response = match self
            .http
            .send(deadline, method, url, headers, Vec::new())
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                return Err(unknown_wire_error(
                    BinanceErrorKind::Uncertain,
                    None,
                    classify_http_error(err),
                ));
            }
        };
        let status = response.status();
        let raw_body = match read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await {
            Ok(bytes) => bytes,
            Err(reason) => {
                return Err(unknown_wire_error(
                    BinanceErrorKind::Uncertain,
                    None,
                    reason,
                ));
            }
        };
        Ok(RawBinanceHttpResponse {
            status,
            body: raw_body,
        })
    }
}
