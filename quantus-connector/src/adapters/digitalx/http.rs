//! DigitalX Open API v2 `NoRetry` HTTP transport with exact wire-byte HMAC signing.
use qb_http_client::{header::HeaderMap, Method, NoRetry};
use qb_types::time::{Clock, Deadline, UtcInstant};
use serde_json::Value;

use crate::{
    adapters::digitalx::{
        auth::{
            build_private_headers, encode_form_params, instant_to_unix_ms, sign_digitalx_hmac,
            validate_digitalx_credentials, DigitalXCredentials,
        },
        env::{require_allowed_digitalx_read_origin, require_allowed_digitalx_write_origin},
        errors::{
            sanitize_retry_after, unknown_error, unwrap_digitalx_envelope, DigitalXWireError,
        },
        types::DigitalXConfig,
    },
    core::{
        classify_http_error, normalize_origin, read_body_bounded, ConnectorError, Mode,
        MAX_RESPONSE_BYTES,
    },
};

const SAMPLE_PATH: &str = "/v2/currencyPairs";

pub(crate) struct DigitalXTransport {
    pub(crate) origin: String,
    credentials: DigitalXCredentials,
    allow_approved_external_read_hosts: bool,
    http: NoRetry,
}

impl DigitalXTransport {
    /// Strict loopback/mock transport for guarded writes (ignores external read opt-in).
    pub(crate) fn new_for_write(config: DigitalXConfig) -> Result<Self, ConnectorError> {
        Self::build(config, false)
    }

    /// Read-only transport honoring opt-in `allow_approved_external_read_hosts`.
    pub(crate) fn new_for_read_only(config: DigitalXConfig) -> Result<Self, ConnectorError> {
        let allow_external = config.allow_approved_external_read_hosts;
        Self::build(config, allow_external)
    }

    fn build(
        config: DigitalXConfig,
        allow_approved_external_read_hosts: bool,
    ) -> Result<Self, ConnectorError> {
        validate_digitalx_credentials(&config.credentials)?;
        let origin = normalize_origin(&config.base_url, SAMPLE_PATH)?;
        require_allowed_digitalx_read_origin(&origin, allow_approved_external_read_hosts)?;
        let http = NoRetry::new()
            .map_err(|_| ConnectorError::invalid_config("digitalx_http_init_failed"))?;
        Ok(Self {
            origin,
            credentials: config.credentials,
            allow_approved_external_read_hosts,
            http,
        })
    }

    pub(crate) async fn public_get(
        &self,
        mode: Mode,
        path: &str,
        params: &[(&str, &str)],
        deadline: Deadline,
    ) -> Result<Result<Value, DigitalXWireError>, ConnectorError> {
        reject_live_mode(mode)?;
        require_allowed_digitalx_read_origin(
            &self.origin,
            self.allow_approved_external_read_hosts,
        )?;
        let query = encode_form_params(params);
        let target = if query.is_empty() {
            path.to_owned()
        } else {
            format!("{path}?{query}")
        };
        self.dispatch(Method::GET, &target, HeaderMap::new(), Vec::new(), deadline)
            .await
    }

    pub(crate) async fn signed_get<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        path: &str,
        params: &[(&str, &str)],
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<(Value, UtcInstant), DigitalXWireError>, ConnectorError> {
        reject_live_mode(mode)?;
        require_allowed_digitalx_read_origin(
            &self.origin,
            self.allow_approved_external_read_hosts,
        )?;
        let observed = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let signed = self.sign_params(params, observed)?;
        let target = format!("{path}?{signed}");
        let headers = build_private_headers(&self.credentials, false)?;
        let res = self
            .dispatch(Method::GET, &target, headers, Vec::new(), deadline)
            .await?;
        Ok(res.map(|v| (v, observed)))
    }

    /// Single `NoRetry` signed `POST` (`application/x-www-form-urlencoded`). Never retries.
    pub(crate) async fn signed_post_form<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        path: &str,
        params: &[(&str, &str)],
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<(Value, UtcInstant), DigitalXWireError>, ConnectorError> {
        reject_live_mode(mode)?;
        require_allowed_digitalx_write_origin(&self.origin)?;
        let observed = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let signed_body = self.sign_params(params, observed)?;
        let headers = build_private_headers(&self.credentials, true)?;
        let res = self
            .dispatch(
                Method::POST,
                path,
                headers,
                signed_body.into_bytes(),
                deadline,
            )
            .await?;
        Ok(res.map(|v| (v, observed)))
    }

    /// Single `NoRetry` signed `DELETE` (query string signed). Never retries.
    pub(crate) async fn signed_delete<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        path: &str,
        params: &[(&str, &str)],
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<(Value, UtcInstant), DigitalXWireError>, ConnectorError> {
        reject_live_mode(mode)?;
        require_allowed_digitalx_write_origin(&self.origin)?;
        let observed = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let signed = self.sign_params(params, observed)?;
        let target = format!("{path}?{signed}");
        let headers = build_private_headers(&self.credentials, false)?;
        let res = self
            .dispatch(Method::DELETE, &target, headers, Vec::new(), deadline)
            .await?;
        Ok(res.map(|v| (v, observed)))
    }

    fn sign_params(
        &self,
        params: &[(&str, &str)],
        observed: UtcInstant,
    ) -> Result<String, ConnectorError> {
        let acct = self.credentials.account_seq().to_string();
        let ts = instant_to_unix_ms(observed)?.to_string();
        let mut all = Vec::with_capacity(params.len().saturating_add(2));
        all.extend_from_slice(params);
        all.push(("accountSeq", acct.as_str()));
        all.push(("timestamp", ts.as_str()));
        let encoded = encode_form_params(&all);
        let sig = sign_digitalx_hmac(&self.credentials, &encoded)?;
        Ok(format!("{encoded}&signature={sig}"))
    }

    async fn dispatch(
        &self,
        method: Method,
        target: &str,
        headers: HeaderMap,
        body: Vec<u8>,
        deadline: Deadline,
    ) -> Result<Result<Value, DigitalXWireError>, ConnectorError> {
        if !NoRetry::preserves_target(&self.origin, target) {
            return Err(ConnectorError::invalid_config("digitalx_invalid_target"));
        }
        let url = format!("{}{target}", self.origin);
        let mut response = match self.http.send(deadline, method, &url, headers, body).await {
            Ok(resp) => resp,
            Err(err) => {
                return Ok(Err(unknown_error(
                    0,
                    None,
                    format!("digitalx_{}", classify_http_error(err)),
                )));
            }
        };
        let status = response.status();
        let retry_after = sanitize_retry_after(
            response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()),
        );
        let raw_body = match read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await {
            Ok(bytes) => bytes,
            Err(reason) => {
                return Ok(Err(unknown_error(
                    status.as_u16(),
                    retry_after,
                    format!("digitalx_{reason}"),
                )));
            }
        };
        Ok(unwrap_digitalx_envelope(status, &raw_body, retry_after))
    }
}

pub(crate) fn reject_live_mode(mode: Mode) -> Result<(), ConnectorError> {
    if mode == Mode::Live {
        return Err(ConnectorError::write_disabled(
            "digitalx_live_mode_forbidden",
        ));
    }
    Ok(())
}
