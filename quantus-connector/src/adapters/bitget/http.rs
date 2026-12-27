//! Bitget V2/V3 HTTP transport (`NoRetry`), verbatim signing, UTA v3 state, and `Mode::Live` guard.
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use qb_http_client::{header::HeaderMap, Method, NoRetry, StatusCode};
use qb_types::time::{Clock, Deadline, UtcInstant};

use crate::{
    adapters::bitget::{
        auth::{
            build_public_headers, build_signed_headers, validate_broker_id, validate_credentials,
            BitgetCredentials,
        },
        env::{require_allowed_bitget_origin, require_allowed_bitget_read_origin},
        errors::{
            unknown_wire_error, unwrap_bitget_envelope, BitgetEnvelope, BitgetErrorKind,
            BitgetWireError,
        },
        BitgetAccountMode, BitgetConfig,
    },
    core::{
        classify_http_error, normalize_origin, read_body_bounded, ConnectorError, Market, Mode,
        Product, Scope, Venue, MAX_RESPONSE_BYTES,
    },
};

const SAMPLE_BITGET_PATH: &str = "/api/v2/spot/public/symbols";

pub(crate) struct BitgetTransport {
    pub(crate) origin: String,
    credentials: BitgetCredentials,
    pub(crate) demo: bool,
    pub(crate) account_mode: BitgetAccountMode,
    uta_detected: AtomicBool,
    broker_id: Option<String>,
    pub(crate) max_pages: usize,
    allow_approved_external_read_hosts: bool,
    http_attempts: AtomicUsize,
    live_write_calls: AtomicUsize,
    http: NoRetry,
}

pub(crate) struct RawBitgetHttpResponse {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Vec<u8>,
}

/// Identifies whether a response came from Classic V2 or Unified Trading Account V3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BitgetApiVersion {
    ClassicV2,
    UnifiedV3,
}

/// Pair of Classic V2 and UTA V3 GET endpoints/params for single `40085` fallback.
pub(crate) struct UtaGetRoute<'a> {
    pub(crate) v2_path: &'a str,
    pub(crate) v2_params: &'a [(&'a str, &'a str)],
    pub(crate) v3_path: &'a str,
    pub(crate) v3_params: &'a [(&'a str, &'a str)],
}

impl BitgetTransport {
    /// Strict mock/loopback transport constructor used by guarded write clients (`BitgetOrderClient`).
    ///
    /// Unconditionally ignores `config.allow_approved_external_read_hosts`.
    pub(crate) fn new(config: BitgetConfig) -> Result<Self, ConnectorError> {
        Self::build(config, false)
    }

    /// Read-only transport constructor honoring `config.allow_approved_external_read_hosts`.
    pub(crate) fn new_for_read_only(config: BitgetConfig) -> Result<Self, ConnectorError> {
        let allow_external = config.allow_approved_external_read_hosts;
        Self::build(config, allow_external)
    }

    fn build(
        config: BitgetConfig,
        allow_approved_external_read_hosts: bool,
    ) -> Result<Self, ConnectorError> {
        validate_credentials(&config.credentials)?;
        if let Some(code) = &config.broker_id {
            validate_broker_id(code)?;
        }
        if config.max_pages == 0 {
            return Err(ConnectorError::invalid_config("invalid_bitget_max_pages"));
        }
        // Demo (paptrading) UTA requires its own unverified header contract -> fail closed.
        if config.demo && config.account_mode == BitgetAccountMode::UnifiedV3 {
            return Err(ConnectorError::invalid_config(
                "bitget_demo_uta_unsupported",
            ));
        }
        let origin = normalize_origin(&config.base_url, SAMPLE_BITGET_PATH)?;
        require_allowed_bitget_read_origin(&origin, allow_approved_external_read_hosts)?;
        let http = NoRetry::new()
            .map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
        let initial_uta = config.account_mode == BitgetAccountMode::UnifiedV3;
        Ok(Self {
            origin,
            credentials: config.credentials,
            demo: config.demo,
            account_mode: config.account_mode,
            uta_detected: AtomicBool::new(initial_uta),
            broker_id: config.broker_id,
            max_pages: config.max_pages,
            allow_approved_external_read_hosts,
            http_attempts: AtomicUsize::new(0),
            live_write_calls: AtomicUsize::new(0),
            http,
        })
    }

    /// Returns `"SUSDT-FUTURES"` in demo mode, `"USDT-FUTURES"` otherwise.
    pub(crate) fn product_type(&self) -> &'static str {
        if self.demo {
            "SUSDT-FUTURES"
        } else {
            "USDT-FUTURES"
        }
    }

    pub(crate) fn is_uta(&self) -> bool {
        self.uta_detected.load(Ordering::Acquire)
    }

    /// Marks this transport instance as UTA (v3) on `40085`. Never auto-switches in demo mode.
    pub(crate) fn try_mark_uta(&self) -> bool {
        if self.demo || self.account_mode == BitgetAccountMode::ClassicOnly {
            return false;
        }
        self.uta_detected.store(true, Ordering::Release);
        true
    }

    pub(crate) fn http_attempts(&self) -> usize {
        self.http_attempts.load(Ordering::Relaxed)
    }

    pub(crate) fn live_write_calls(&self) -> usize {
        self.live_write_calls.load(Ordering::Relaxed)
    }

    pub(crate) async fn public_get<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        path: &str,
        params: &[(&str, &str)],
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<(BitgetEnvelope, UtcInstant), BitgetWireError>, ConnectorError> {
        reject_live_mode(mode)?;
        require_allowed_bitget_read_origin(&self.origin, self.allow_approved_external_read_hosts)?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let target = format_target(path, &encode_query_string(params));
        if !NoRetry::preserves_target(&self.origin, &target) {
            return Err(ConnectorError::invalid_config("invalid_bitget_target"));
        }
        let headers = build_public_headers(self.broker_id.as_deref())?;
        let url = format!("{}{target}", self.origin);
        let resp = match self
            .send_raw(Method::GET, &url, headers, Vec::new(), deadline)
            .await
        {
            Ok(resp) => resp,
            Err(err) => return Ok(Err(err)),
        };
        Ok(
            unwrap_bitget_envelope(resp.status, &resp.headers, &resp.body)
                .map(|env| (env, observed_at)),
        )
    }

    /// Signs the exact wire request target (`path` + optional `?query`) and sends over `NoRetry`.
    pub(crate) async fn signed_get<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        path: &str,
        params: &[(&str, &str)],
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<(BitgetEnvelope, UtcInstant), BitgetWireError>, ConnectorError> {
        reject_live_mode(mode)?;
        require_allowed_bitget_read_origin(&self.origin, self.allow_approved_external_read_hosts)?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let target = format_target(path, &encode_query_string(params));
        if !NoRetry::preserves_target(&self.origin, &target) {
            return Err(ConnectorError::invalid_config("invalid_bitget_target"));
        }
        let headers = build_signed_headers(
            &self.credentials,
            self.broker_id.as_deref(),
            self.demo,
            observed_at,
            "GET",
            &target,
            "",
        )?;
        let url = format!("{}{target}", self.origin);
        let resp = match self
            .send_raw(Method::GET, &url, headers, Vec::new(), deadline)
            .await
        {
            Ok(resp) => resp,
            Err(err) => return Ok(Err(err)),
        };
        Ok(
            unwrap_bitget_envelope(resp.status, &resp.headers, &resp.body)
                .map(|env| (env, observed_at)),
        )
    }

    /// Calls Classic V2 `signed_get`, switching once to UTA V3 on `code == "40085"` (when allowed).
    pub(crate) async fn signed_get_with_uta<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        route: &UtaGetRoute<'_>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<
        Result<(BitgetApiVersion, BitgetEnvelope, UtcInstant), BitgetWireError>,
        ConnectorError,
    > {
        if self.is_uta() {
            return Ok(self
                .signed_get(mode, route.v3_path, route.v3_params, clock, deadline)
                .await?
                .map(|(env, ts)| (BitgetApiVersion::UnifiedV3, env, ts)));
        }
        match self
            .signed_get(mode, route.v2_path, route.v2_params, clock, deadline)
            .await?
        {
            Ok((env, ts)) => Ok(Ok((BitgetApiVersion::ClassicV2, env, ts))),
            Err(err) if err.kind == BitgetErrorKind::UnifiedAccountMode && self.try_mark_uta() => {
                Ok(self
                    .signed_get(mode, route.v3_path, route.v3_params, clock, deadline)
                    .await?
                    .map(|(env, ts)| (BitgetApiVersion::UnifiedV3, env, ts)))
            }
            Err(err) => Ok(Err(err)),
        }
    }

    /// Signs `raw_json_body` verbatim and sends those exact bytes over `NoRetry` to a mock origin.
    pub(crate) async fn signed_post_raw<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        path: &str,
        raw_json_body: String,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<RawBitgetHttpResponse, BitgetWireError>, ConnectorError> {
        reject_live_mode(mode)?;
        require_allowed_bitget_origin(&self.origin)?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        if !NoRetry::preserves_target(&self.origin, path) {
            return Err(ConnectorError::invalid_config("invalid_bitget_target"));
        }
        let headers = build_signed_headers(
            &self.credentials,
            self.broker_id.as_deref(),
            self.demo,
            observed_at,
            "POST",
            path,
            &raw_json_body,
        )?;
        let url = format!("{}{path}", self.origin);
        Ok(self
            .send_raw(
                Method::POST,
                &url,
                headers,
                raw_json_body.into_bytes(),
                deadline,
            )
            .await)
    }

    async fn send_raw(
        &self,
        method: Method,
        url: &str,
        headers: HeaderMap,
        body: Vec<u8>,
        deadline: Deadline,
    ) -> Result<RawBitgetHttpResponse, BitgetWireError> {
        self.http_attempts.fetch_add(1, Ordering::Relaxed);
        let mut response = match self.http.send(deadline, method, url, headers, body).await {
            Ok(resp) => resp,
            Err(err) => return Err(unknown_wire_error(0, classify_http_error(err))),
        };
        let status = response.status();
        let resp_headers = response.headers().clone();
        let raw_body = match read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await {
            Ok(bytes) => bytes,
            Err(reason) => return Err(unknown_wire_error(status.as_u16(), reason)),
        };
        Ok(RawBitgetHttpResponse {
            status,
            headers: resp_headers,
            body: raw_body,
        })
    }
}

pub(crate) fn reject_live_mode(mode: Mode) -> Result<(), ConnectorError> {
    if mode == Mode::Live {
        return Err(ConnectorError::unsupported("bitget_live_mode_forbidden"));
    }
    Ok(())
}

pub(crate) fn validate_bitget_read_scope(scope: &Scope) -> Result<(), ConnectorError> {
    if scope.venue != Venue::Bitget {
        return Err(ConnectorError::unsupported("venue_mismatch"));
    }
    reject_live_mode(scope.mode)?;
    if scope.market != Market::Crypto {
        return Err(ConnectorError::unsupported("unsupported_market"));
    }
    match scope.product {
        Product::Spot | Product::Linear => Ok(()),
        Product::Future | Product::Option => {
            Err(ConnectorError::unsupported("unsupported_bitget_product"))
        }
    }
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
