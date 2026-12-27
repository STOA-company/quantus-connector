//! Shared single-shot `NoRetry` HTTP transport for KRW spot adapters.
use qb_http_client::{header::HeaderMap, Method, NoRetry, StatusCode};
use qb_types::time::Deadline;

use crate::{
    adapters::krw_common::{
        env::{
            reject_live_mode, require_allowed_krw_read_origin, require_allowed_krw_write_origin,
        },
        errors::KrwWireError,
        KrwVenue,
    },
    core::{
        classify_http_error, normalize_origin, read_body_bounded, ConnectorError, Mode,
        MAX_RESPONSE_BYTES,
    },
};

pub(crate) struct RawKrwHttpResponse {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Vec<u8>,
}

pub(crate) struct KrwHttpTransport {
    venue: KrwVenue,
    origin: String,
    allow_approved_external_read_hosts: bool,
    write_only_mock: bool,
    http: NoRetry,
}

impl KrwHttpTransport {
    /// Read-only transport constructor. Defaults to loopback/mock unless `allow_external` is true,
    /// in which case ONLY the single pinned official HTTPS host for `venue` is accepted.
    pub(crate) fn new_read_only(
        venue: KrwVenue,
        base_url: &str,
        sample_path: &str,
        allow_external: bool,
    ) -> Result<Self, ConnectorError> {
        let origin = normalize_origin(base_url, sample_path)?;
        require_allowed_krw_read_origin(venue, &origin, allow_external)?;
        let http = NoRetry::new()
            .map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
        Ok(Self {
            venue,
            origin,
            allow_approved_external_read_hosts: allow_external,
            write_only_mock: false,
            http,
        })
    }

    /// Strict write transport constructor: UNCONDITIONALLY requires loopback / mock hosts.
    pub(crate) fn new_write_mock_only(
        venue: KrwVenue,
        base_url: &str,
        sample_path: &str,
    ) -> Result<Self, ConnectorError> {
        let origin = normalize_origin(base_url, sample_path)?;
        require_allowed_krw_write_origin(venue, &origin)?;
        let http = NoRetry::new()
            .map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
        Ok(Self {
            venue,
            origin,
            allow_approved_external_read_hosts: false,
            write_only_mock: true,
            http,
        })
    }

    pub(crate) async fn send_read(
        &self,
        mode: Mode,
        target: &str,
        headers: HeaderMap,
        deadline: Deadline,
    ) -> Result<Result<RawKrwHttpResponse, KrwWireError>, ConnectorError> {
        reject_live_mode(self.venue, mode)?;
        require_allowed_krw_read_origin(
            self.venue,
            &self.origin,
            self.allow_approved_external_read_hosts,
        )?;
        self.send_checked(Method::GET, target, headers, Vec::new(), deadline)
            .await
    }

    pub(crate) async fn send_write(
        &self,
        mode: Mode,
        method: Method,
        target: &str,
        headers: HeaderMap,
        body: Vec<u8>,
        deadline: Deadline,
    ) -> Result<Result<RawKrwHttpResponse, KrwWireError>, ConnectorError> {
        reject_live_mode(self.venue, mode)?;
        if !self.write_only_mock {
            return Err(ConnectorError::write_disabled(format!(
                "{}_write_on_read_transport",
                self.venue.as_wire_str()
            )));
        }
        require_allowed_krw_write_origin(self.venue, &self.origin)?;
        self.send_checked(method, target, headers, body, deadline)
            .await
    }

    async fn send_checked(
        &self,
        method: Method,
        target: &str,
        headers: HeaderMap,
        body: Vec<u8>,
        deadline: Deadline,
    ) -> Result<Result<RawKrwHttpResponse, KrwWireError>, ConnectorError> {
        if !NoRetry::preserves_target(&self.origin, target) {
            return Err(ConnectorError::invalid_config(format!(
                "invalid_{}_target",
                self.venue.as_wire_str()
            )));
        }
        let url = format!("{}{target}", self.origin);
        let mut resp = match self.http.send(deadline, method, &url, headers, body).await {
            Ok(resp) => resp,
            Err(err) => {
                let reason = format!("{}_{}", self.venue.as_wire_str(), classify_http_error(err));
                return Ok(Err(KrwWireError::unknown(self.venue, None, reason)));
            }
        };
        let status = resp.status();
        let resp_headers = resp.headers().clone();
        match read_body_bounded(&mut resp, MAX_RESPONSE_BYTES).await {
            Ok(bytes) => Ok(Ok(RawKrwHttpResponse {
                status,
                headers: resp_headers,
                body: bytes,
            })),
            Err(reason) => Ok(Err(KrwWireError::unknown(
                self.venue,
                Some(status.as_u16()),
                format!("{}_{reason}", self.venue.as_wire_str()),
            ))),
        }
    }
}

pub(crate) fn format_target(path: &str, query: &str) -> String {
    if query.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{query}")
    }
}
