//! DBFI `NoRetry` HTTP transport, 2-layer transport guards, and strict `cont_yn`/`cont_key` pagination.
use std::fmt;

use qb_http_client::{
    header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE},
    Method, NoRetry, StatusCode,
};
use qb_types::{
    time::{Clock, Deadline},
    Observed, Secret,
};
use serde_json::{Map, Value};

use crate::{
    adapters::dbfi::{
        env::{
            is_allowed_dbfi_read_post_path, require_mock_env, require_mock_env_and_host_for_write,
            validate_read_origin_host, DbfiEnv, DbfiUsVenue, MAX_DBFI_CONFIG_PAGES,
        },
        errors::{classify_read_rsp_cd, DbfiOrderError},
        json::parse_json_reject_duplicate_keys,
        types::DbfiConfig,
    },
    core::{
        classify_http_error, normalize_origin, read_body_bounded, ConnectorError,
        MAX_RESPONSE_BYTES,
    },
    page::{collect_pages, CollectedPages, Page},
};

const CONT_YN_HEADER: HeaderName = HeaderName::from_static("cont_yn");
const CONT_KEY_HEADER: HeaderName = HeaderName::from_static("cont_key");
const SAMPLE_ORIGIN_TARGET: &str = "/api/v1/quote/kr-stock/inquiry/price";

pub(crate) struct DbfiHttpResponse {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Vec<u8>,
}

/// Single-attempt (`NoRetry`) DBFI HTTP transport with masked token `Debug` and host allowlist.
pub(crate) struct DbfiTransport {
    pub(crate) env: DbfiEnv,
    pub(crate) origin: String,
    pub(crate) demo_verified: bool,
    pub(crate) dry_run: bool,
    pub(crate) allow_overseas: bool,
    pub(crate) allow_close_orders: bool,
    pub(crate) max_pages: usize,
    pub(crate) us_venue: Option<DbfiUsVenue>,
    pub(crate) is_integrated: bool,
    allow_approved_external_read_hosts: bool,
    access_token: Option<Secret<String>>,
    http: NoRetry,
}

impl fmt::Debug for DbfiTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbfiTransport")
            .field("env", &self.env)
            .field("origin", &self.origin)
            .field("demo_verified", &self.demo_verified)
            .field("dry_run", &self.dry_run)
            .field("allow_overseas", &self.allow_overseas)
            .field("allow_close_orders", &self.allow_close_orders)
            .field("max_pages", &self.max_pages)
            .field("us_venue", &self.us_venue)
            .field("is_integrated", &self.is_integrated)
            .field(
                "allow_approved_external_read_hosts",
                &self.allow_approved_external_read_hosts,
            )
            .field("has_access_token", &self.access_token.is_some())
            .finish()
    }
}

/// Error distinguishing proven pre-send failure (`NotSent`) from post-dispatch uncertainty (`Unknown`).
pub(crate) enum DbfiPostError {
    PreSend(String),
    Transport(String),
}

impl DbfiTransport {
    /// Layer 1 construction guard for write clients: strictly blocks `Prod` and any non-mock host.
    pub(crate) fn new(config: DbfiConfig) -> Result<Self, ConnectorError> {
        Self::build(config, false)
    }

    /// Layer 1 construction guard for read-only adapters: honors pinned external HTTPS opt-in.
    pub(crate) fn new_for_read_only(config: DbfiConfig) -> Result<Self, ConnectorError> {
        let allow_external = config.allow_approved_external_read_hosts;
        Self::build(config, allow_external)
    }

    fn build(
        config: DbfiConfig,
        allow_approved_external_read_hosts: bool,
    ) -> Result<Self, ConnectorError> {
        require_mock_env(config.env)?;
        let origin = normalize_origin(&config.base_url, SAMPLE_ORIGIN_TARGET)?;
        validate_read_origin_host(&origin, allow_approved_external_read_hosts)?;
        if config.max_pages == 0 || config.max_pages > MAX_DBFI_CONFIG_PAGES {
            return Err(ConnectorError::invalid_config("invalid_dbfi_max_pages"));
        }
        if let Some(token) = &config.access_token {
            let bearer = format!("Bearer {}", token.expose());
            if token.expose().is_empty()
                || token.expose().trim() != token.expose()
                || HeaderValue::from_str(&bearer).is_err()
            {
                return Err(ConnectorError::invalid_config("invalid_dbfi_access_token"));
            }
        }
        let http = NoRetry::new()
            .map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
        Ok(Self {
            env: config.env,
            origin,
            demo_verified: config.demo_verified,
            dry_run: config.dry_run,
            allow_overseas: config.allow_overseas,
            allow_close_orders: config.allow_close_orders,
            max_pages: config.max_pages,
            us_venue: config.us_venue,
            is_integrated: config.is_integrated,
            allow_approved_external_read_hosts,
            access_token: config.access_token,
            http,
        })
    }

    pub(crate) fn require_mock_for_write(&self) -> Result<(), DbfiOrderError> {
        require_mock_env_and_host_for_write(self.env, &self.origin)
    }

    /// Layer 2 pre-send write guard + single `NoRetry` POST (`0` automatic retries; mock hosts only).
    pub(crate) async fn post_json(
        &self,
        path: &str,
        body: Vec<u8>,
        continuation: Option<&str>,
        deadline: Deadline,
    ) -> Result<DbfiHttpResponse, DbfiPostError> {
        self.post_json_inner(path, body, continuation, deadline, false)
            .await
    }

    async fn post_json_inner(
        &self,
        path: &str,
        body: Vec<u8>,
        continuation: Option<&str>,
        deadline: Deadline,
        allow_external_read: bool,
    ) -> Result<DbfiHttpResponse, DbfiPostError> {
        if self.env.is_prod()
            || validate_read_origin_host(&self.origin, allow_external_read).is_err()
        {
            return Err(DbfiPostError::PreSend(
                "dbfi_live_mode_forbidden".to_owned(),
            ));
        }
        if allow_external_read && !is_allowed_dbfi_read_post_path(path) {
            return Err(DbfiPostError::PreSend(
                "dbfi_non_readonly_post_path_forbidden".to_owned(),
            ));
        }
        if !NoRetry::preserves_target(&self.origin, path) {
            return Err(DbfiPostError::PreSend(
                "dbfi_invalid_request_target".to_owned(),
            ));
        }
        let headers = self
            .build_headers(continuation)
            .map_err(DbfiPostError::PreSend)?;
        let url = format!("{}{path}", self.origin);
        let mut response = self
            .http
            .send(deadline, Method::POST, &url, headers, body)
            .await
            .map_err(|err| DbfiPostError::Transport(classify_http_error(err)))?;
        let status = response.status();
        let resp_headers = response.headers().clone();
        let raw_body = read_body_bounded(&mut response, MAX_RESPONSE_BYTES)
            .await
            .map_err(DbfiPostError::Transport)?;
        Ok(DbfiHttpResponse {
            status,
            headers: resp_headers,
            body: raw_body,
        })
    }

    /// Single-page read POST pinned to `DBFI_READ_ONLY_POST_PATHS` (`0`-HTTP rejection for
    /// order/cancel/unknown paths on mock and opted-in external hosts), HTTP 200, strict JSON, and `rsp_cd == "00000"`.
    pub(crate) async fn post_read_object(
        &self,
        path: &str,
        body: &Value,
        continuation: Option<&str>,
        deadline: Deadline,
    ) -> Result<(Map<String, Value>, HeaderMap), String> {
        if !is_allowed_dbfi_read_post_path(path) {
            return Err("dbfi_non_readonly_post_path_forbidden".to_owned());
        }
        let bytes =
            serde_json::to_vec(body).map_err(|_| "dbfi_body_serialize_failed".to_owned())?;
        let resp = match self
            .post_json_inner(
                path,
                bytes,
                continuation,
                deadline,
                self.allow_approved_external_read_hosts,
            )
            .await
        {
            Ok(r) => r,
            Err(DbfiPostError::PreSend(reason) | DbfiPostError::Transport(reason)) => {
                return Err(reason);
            }
        };
        if resp.status != StatusCode::OK {
            return Err(format!("dbfi_http_status_{}", resp.status.as_u16()));
        }
        let obj = parse_json_reject_duplicate_keys(&resp.body)?;
        classify_read_rsp_cd(&obj)?;
        Ok((obj, resp.headers))
    }

    /// Single-page read POST that also rejects unexpected `cont_yn == "Y"` truncation.
    pub(crate) async fn post_single_page_read(
        &self,
        path: &str,
        body: &Value,
        deadline: Deadline,
    ) -> Result<Map<String, Value>, String> {
        let (obj, headers) = self.post_read_object(path, body, None, deadline).await?;
        if let Some(cont_yn) = single_header_str(&headers, &CONT_YN_HEADER, "cont_yn")? {
            if cont_yn.trim() == "Y" {
                return Err("dbfi_unexpected_continuation_page".to_owned());
            }
        }
        Ok(obj)
    }

    /// Paginated read collector enforcing `cont_yn`/`cont_key` termination, cycle rejection, and `max_pages`.
    pub(crate) async fn collect_paginated_pages<C: Clock + ?Sized>(
        &self,
        path: &str,
        body: &Value,
        clock: &C,
        deadline: Deadline,
    ) -> Observed<CollectedPages<Map<String, Value>>> {
        collect_pages(self.max_pages, |cursor| async move {
            let (obj, headers) = match self
                .post_read_object(path, body, cursor.as_deref(), deadline)
                .await
            {
                Ok(pair) => pair,
                Err(reason) => return Observed::Unknown { reason },
            };
            let (end, next_cursor) = match parse_continuation_headers(&headers) {
                Ok(pair) => pair,
                Err(reason) => return Observed::Unknown { reason },
            };
            let Ok(observed_at) = clock.now() else {
                return Observed::Unknown {
                    reason: "dbfi_clock_failure".to_owned(),
                };
            };
            Observed::Known(Page {
                items: vec![obj],
                end,
                next_cursor,
                observed_at,
            })
        })
        .await
    }

    fn build_headers(&self, continuation: Option<&str>) -> Result<HeaderMap, String> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        match continuation {
            Some(cont_key) => {
                let key_val = HeaderValue::from_str(cont_key)
                    .map_err(|_| "dbfi_invalid_cont_key_header".to_owned())?;
                headers.insert(CONT_YN_HEADER, HeaderValue::from_static("Y"));
                headers.insert(CONT_KEY_HEADER, key_val);
            }
            None => {
                headers.insert(CONT_YN_HEADER, HeaderValue::from_static("N"));
            }
        }
        if let Some(token) = &self.access_token {
            let bearer = format!("Bearer {}", token.expose());
            let value = HeaderValue::from_str(&bearer)
                .map_err(|_| "invalid_dbfi_access_token".to_owned())?;
            headers.insert(AUTHORIZATION, value);
        }
        Ok(headers)
    }
}

/// Parses DBFI `cont_yn`/`cont_key` response headers strictly:
/// - Missing or invalid `cont_yn` -> `Err` (`Unknown`)
/// - `cont_yn == "Y"` without non-empty `cont_key` -> `Err` (`Unknown`)
/// - `cont_yn == "N"` with non-empty `cont_key` -> `Err` (`Unknown`)
pub(crate) fn parse_continuation_headers(
    headers: &HeaderMap,
) -> Result<(bool, Option<String>), String> {
    let cont_yn = single_header_str(headers, &CONT_YN_HEADER, "cont_yn")?
        .ok_or_else(|| "dbfi_missing_cont_yn".to_owned())?;
    let cont_key = single_header_str(headers, &CONT_KEY_HEADER, "cont_key")?
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match cont_yn.trim() {
        "N" => match cont_key {
            None => Ok((true, None)),
            Some(_) => Err("dbfi_contradictory_cont_key_on_end".to_owned()),
        },
        "Y" => {
            let key = cont_key.ok_or_else(|| "dbfi_incomplete_page_missing_cont_key".to_owned())?;
            Ok((false, Some(key.to_owned())))
        }
        _ => Err("dbfi_invalid_cont_yn".to_owned()),
    }
}

fn single_header_str<'a>(
    headers: &'a HeaderMap,
    name: &HeaderName,
    label: &str,
) -> Result<Option<&'a str>, String> {
    let mut values = headers.get_all(name).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(format!("dbfi_duplicate_{label}_header"));
    }
    first
        .to_str()
        .map(Some)
        .map_err(|_| format!("dbfi_invalid_{label}_header"))
}
