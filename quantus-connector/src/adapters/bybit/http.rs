//! Bybit V5 HTTP transport (`NoRetry`), exact wire query/body signing, and `Mode::Live` blocking.
use qb_http_client::{Method, NoRetry, StatusCode};
use qb_types::time::{Clock, Deadline, UtcInstant};

use crate::{
    adapters::bybit::{
        auth::{
            attach_order_attribution, build_public_headers, build_signed_headers,
            validate_credentials, validate_recv_window, validate_referer, BybitCredentials,
        },
        env::{require_allowed_bybit_origin, require_allowed_bybit_read_origin},
        errors::{unwrap_bybit_envelope, BybitEnvelope, BybitErrorKind, BybitWireError},
        BybitConfig,
    },
    core::{
        classify_http_error, normalize_origin, read_body_bounded, ConnectorError, Market, Mode,
        Product, Scope, Venue, MAX_RESPONSE_BYTES,
    },
};

const SAMPLE_BYBIT_PATH: &str = "/v5/account/info";

pub(crate) struct BybitTransport {
    pub(crate) origin: String,
    credentials: BybitCredentials,
    recv_window: String,
    referer: Option<String>,
    attribution: Option<crate::BybitRefererCode>,
    pub(crate) max_pages: usize,
    allow_approved_external_read_hosts: bool,
    http: NoRetry,
}

pub(crate) struct RawBybitHttpResponse {
    pub(crate) status: StatusCode,
    pub(crate) body: Vec<u8>,
}

impl BybitTransport {
    /// Strict mock/loopback transport constructor used by guarded write clients (`BybitOrderClient`).
    pub(crate) fn new(config: BybitConfig) -> Result<Self, ConnectorError> {
        Self::build(config, false)
    }

    /// Read-only transport constructor honoring `config.allow_approved_external_read_hosts`.
    pub(crate) fn new_for_read_only(config: BybitConfig) -> Result<Self, ConnectorError> {
        let allow_external = config.allow_approved_external_read_hosts;
        Self::build(config, allow_external)
    }

    fn build(
        config: BybitConfig,
        allow_approved_external_read_hosts: bool,
    ) -> Result<Self, ConnectorError> {
        validate_credentials(&config.credentials)?;
        validate_recv_window(&config.recv_window)?;
        if let Some(ref_val) = &config.referer {
            validate_referer(ref_val)?;
        }
        if config.max_pages == 0 {
            return Err(ConnectorError::invalid_config("invalid_bybit_max_pages"));
        }
        let origin = normalize_origin(&config.base_url, SAMPLE_BYBIT_PATH)?;
        require_allowed_bybit_read_origin(&origin, allow_approved_external_read_hosts)?;
        let http = NoRetry::new()
            .map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
        Ok(Self {
            origin,
            credentials: config.credentials,
            recv_window: config.recv_window,
            referer: config.referer,
            attribution: config.attribution,
            max_pages: config.max_pages,
            allow_approved_external_read_hosts,
            http,
        })
    }

    pub(crate) async fn public_get<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        path: &str,
        params: &[(&str, &str)],
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<(BybitEnvelope, UtcInstant), BybitWireError>, ConnectorError> {
        reject_live_mode(mode)?;
        require_allowed_bybit_read_origin(&self.origin, self.allow_approved_external_read_hosts)?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let query = encode_query_string(params);
        let target = format_target(path, &query);
        if !NoRetry::preserves_target(&self.origin, &target) {
            return Err(ConnectorError::invalid_config("invalid_bybit_target"));
        }
        let headers = build_public_headers(self.referer.as_deref())?;
        let url = format!("{}{target}", self.origin);
        let resp = match self
            .send_raw(Method::GET, &url, headers, Vec::new(), deadline)
            .await
        {
            Ok(resp) => resp,
            Err(err) => return Ok(Err(err)),
        };
        match unwrap_bybit_envelope(resp.status, &resp.body) {
            Ok(env) => Ok(Ok((env, observed_at))),
            Err(err) => Ok(Err(err)),
        }
    }

    /// Signs the exact wire query string once and sends that same target over `NoRetry`.
    pub(crate) async fn signed_get<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        path: &str,
        params: &[(&str, &str)],
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<(BybitEnvelope, UtcInstant), BybitWireError>, ConnectorError> {
        reject_live_mode(mode)?;
        require_allowed_bybit_read_origin(&self.origin, self.allow_approved_external_read_hosts)?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let query = encode_query_string(params);
        let target = format_target(path, &query);
        if !NoRetry::preserves_target(&self.origin, &target) {
            return Err(ConnectorError::invalid_config("invalid_bybit_target"));
        }
        let headers = build_signed_headers(
            &self.credentials,
            &self.recv_window,
            self.referer.as_deref(),
            observed_at,
            &query,
            false,
        )?;
        let url = format!("{}{target}", self.origin);
        let resp = match self
            .send_raw(Method::GET, &url, headers, Vec::new(), deadline)
            .await
        {
            Ok(resp) => resp,
            Err(err) => return Ok(Err(err)),
        };
        match unwrap_bybit_envelope(resp.status, &resp.body) {
            Ok(env) => Ok(Ok((env, observed_at))),
            Err(err) => Ok(Err(err)),
        }
    }

    /// Signs `raw_json_body` verbatim and transmits those exact bytes over `NoRetry` without re-serializing.
    pub(crate) async fn signed_post_raw<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        path: &str,
        raw_json_body: String,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<RawBybitHttpResponse, BybitWireError>, ConnectorError> {
        reject_live_mode(mode)?;
        require_allowed_bybit_origin(&self.origin)?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        if !NoRetry::preserves_target(&self.origin, path) {
            return Err(ConnectorError::invalid_config("invalid_bybit_target"));
        }
        let mut headers = build_signed_headers(
            &self.credentials,
            &self.recv_window,
            self.referer.as_deref(),
            observed_at,
            &raw_json_body,
            true,
        )?;
        attach_order_attribution(&mut headers, self.attribution.as_ref())?;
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
        headers: qb_http_client::header::HeaderMap,
        body: Vec<u8>,
        deadline: Deadline,
    ) -> Result<RawBybitHttpResponse, BybitWireError> {
        let mut response = match self.http.send(deadline, method, url, headers, body).await {
            Ok(resp) => resp,
            Err(err) => {
                return Err(BybitWireError {
                    kind: BybitErrorKind::Unknown,
                    ret_code: None,
                    ret_msg: String::new(),
                    reason: classify_http_error(err),
                });
            }
        };
        let status = response.status();
        let raw_body = match read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await {
            Ok(bytes) => bytes,
            Err(reason) => {
                return Err(BybitWireError {
                    kind: BybitErrorKind::Unknown,
                    ret_code: None,
                    ret_msg: String::new(),
                    reason,
                });
            }
        };
        Ok(RawBybitHttpResponse {
            status,
            body: raw_body,
        })
    }
}

pub(crate) fn reject_live_mode(mode: Mode) -> Result<(), ConnectorError> {
    if mode == Mode::Live {
        return Err(ConnectorError::unsupported("bybit_live_mode_forbidden"));
    }
    Ok(())
}

pub(crate) fn validate_bybit_read_scope(scope: &Scope) -> Result<(), ConnectorError> {
    if scope.venue != Venue::Bybit {
        return Err(ConnectorError::unsupported("venue_mismatch"));
    }
    reject_live_mode(scope.mode)?;
    if scope.market != Market::Crypto {
        return Err(ConnectorError::unsupported("unsupported_market"));
    }
    match scope.product {
        Product::Spot | Product::Linear => Ok(()),
        Product::Future | Product::Option => {
            Err(ConnectorError::unsupported("unsupported_bybit_product"))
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
