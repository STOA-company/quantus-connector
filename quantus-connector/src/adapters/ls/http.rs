//! LS Securities `NoRetry` HTTP transport, persisted Bearer auth, and single-page read/write POST.
use std::{
    fmt,
    sync::atomic::{AtomicUsize, Ordering},
};

use qb_http_client::{
    header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE},
    Method, NoRetry, StatusCode,
};
use qb_types::{time::Deadline, Secret};
use serde_json::{Map, Value};

use crate::{
    adapters::ls::{
        env::{
            is_allowed_ls_read_endpoint, require_mock_env_and_host_for_write, validate_mac_address,
            validate_mock_loopback_origin, validate_read_origin_with_mock_opt_in, LsEnv, LsUsVenue,
            LS_MAX_PAGES,
        },
        errors::{classify_read_rsp_cd, LsOrderError},
        http_pages::single_header_str,
        json::parse_json_reject_duplicate_keys,
        order_wire::{
            LS_KR_CANCEL_TR, LS_KR_ORDER_PATH, LS_KR_ORDER_TR, LS_US_ORDER_PATH, LS_US_ORDER_TR,
        },
        parse::is_valid_yyyymmdd,
        types::LsConfig,
    },
    core::{
        classify_http_error, is_clean_text, normalize_origin, read_body_bounded, ConnectorError,
        Venue, MAX_RESPONSE_BYTES,
    },
    read_pacer::ReadPacer,
};

pub(crate) const TR_CD_HEADER: HeaderName = HeaderName::from_static("tr_cd");
pub(crate) const TR_CONT_HEADER: HeaderName = HeaderName::from_static("tr_cont");
pub(crate) const TR_CONT_KEY_HEADER: HeaderName = HeaderName::from_static("tr_cont_key");
const MAC_ADDRESS_HEADER: HeaderName = HeaderName::from_static("mac_address");
const SAMPLE_ORIGIN_TARGET: &str = "/stock/market-data";

pub(crate) struct LsHttpResponse {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Vec<u8>,
}

/// Single-attempt (`NoRetry`, 0 redirects) LS HTTP transport with masked token `Debug`.
pub(crate) struct LsTransport {
    pub(crate) env: LsEnv,
    pub(crate) origin: String,
    pub(crate) dry_run: bool,
    pub(crate) writes_verified: bool,
    pub(crate) allow_overseas: bool,
    pub(crate) max_pages: usize,
    pub(crate) bound_account: Option<String>,
    read_account_ref: Option<String>,
    pub(crate) us_venue: Option<LsUsVenue>,
    pub(crate) order_date: Option<String>,
    pub(crate) verify_account_before_write: bool,
    mac_address: String,
    access_token: Secret<String>,
    http: NoRetry,
    pacer: ReadPacer,
    approved_external_read: bool,
    allow_official_mock_read_host: bool,
    http_attempts: AtomicUsize,
}

impl fmt::Debug for LsTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LsTransport")
            .field("env", &self.env)
            .field("origin", &self.origin)
            .field("dry_run", &self.dry_run)
            .field("writes_verified", &self.writes_verified)
            .field("allow_overseas", &self.allow_overseas)
            .field("max_pages", &self.max_pages)
            .field("bound_account_set", &self.bound_account.is_some())
            .field("us_venue", &self.us_venue)
            .field("order_date", &self.order_date)
            .field("has_access_token", &true)
            .finish()
    }
}

/// Error distinguishing proven pre-send failure (`NotSent`) from post-dispatch uncertainty (`Unknown`).
pub(crate) enum LsPostError {
    PreSend(String),
    Transport(String),
}

impl LsTransport {
    /// Layer 1 construction guard: enforces `LsEnv::Mock`, loopback host, valid stored Bearer token,
    /// `is_integrated == false`, `mac_address`, `bound_account`, `order_date`, and `1..=LS_MAX_PAGES`.
    pub(crate) fn new(config: LsConfig) -> Result<Self, ConnectorError> {
        Self::build(config, false, false)
    }

    pub(crate) fn new_read(config: LsConfig, approved: bool) -> Result<Self, ConnectorError> {
        let allow_official_mock_read = config.allow_official_mock_read_host;
        Self::build(config, approved, allow_official_mock_read)
    }

    fn build(
        config: LsConfig,
        approved: bool,
        allow_official_mock_read_host: bool,
    ) -> Result<Self, ConnectorError> {
        let origin = normalize_origin(&config.base_url, SAMPLE_ORIGIN_TARGET)?;
        validate_read_origin_with_mock_opt_in(
            config.env,
            &origin,
            approved,
            allow_official_mock_read_host,
        )?;
        if config.is_integrated {
            return Err(ConnectorError::unsupported(
                "ls_integrated_margin_unverified",
            ));
        }
        if config.max_pages == 0 || config.max_pages > LS_MAX_PAGES {
            return Err(ConnectorError::invalid_config("invalid_ls_max_pages"));
        }
        let raw_token = config.access_token.expose();
        let bearer = format!("Bearer {raw_token}");
        if raw_token.trim().is_empty()
            || raw_token.trim() != raw_token
            || HeaderValue::from_str(&bearer).is_err()
        {
            return Err(ConnectorError::invalid_config("invalid_ls_access_token"));
        }
        validate_mac_address(&config.mac_address)?;
        if let Some(acct) = &config.bound_account {
            if !is_clean_text(acct) {
                return Err(ConnectorError::invalid_config("invalid_ls_bound_account"));
            }
        }
        if let Some(ord_dt) = &config.order_date {
            if !is_valid_yyyymmdd(ord_dt) {
                return Err(ConnectorError::invalid_config("invalid_ls_order_date"));
            }
        }
        let pacer = ReadPacer::new(Venue::Ls, approved && origin.starts_with("https://"));
        let http = NoRetry::new()
            .map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
        Ok(Self {
            env: config.env,
            origin,
            dry_run: config.dry_run,
            writes_verified: config.writes_verified,
            allow_overseas: config.allow_overseas,
            max_pages: config.max_pages,
            bound_account: config.bound_account,
            read_account_ref: config.read_account_ref,
            us_venue: config.us_venue,
            order_date: config.order_date,
            verify_account_before_write: config.verify_account_before_write,
            mac_address: config.mac_address,
            access_token: config.access_token,
            http,
            pacer,
            approved_external_read: approved,
            allow_official_mock_read_host,
            http_attempts: AtomicUsize::new(0),
        })
    }

    pub(crate) fn account_ref(&self) -> Option<&str> {
        self.read_account_ref
            .as_deref()
            .or(self.bound_account.as_deref())
    }

    pub(crate) fn http_attempts(&self) -> usize {
        self.http_attempts.load(Ordering::Relaxed)
    }

    pub(crate) fn require_mock_for_write(&self) -> Result<(), LsOrderError> {
        require_mock_env_and_host_for_write(self.env, &self.origin)
    }

    /// Layer 2 pre-send guard + single `NoRetry` POST (`0` retries, `0` redirects; loopback only).
    async fn post_json(
        &self,
        path: &str,
        tr_cd: &str,
        body: Vec<u8>,
        continuation: Option<&str>,
        deadline: Deadline,
    ) -> Result<LsHttpResponse, LsPostError> {
        let permitted = if is_allowed_ls_read_endpoint(path, tr_cd) {
            validate_read_origin_with_mock_opt_in(
                self.env,
                &self.origin,
                self.approved_external_read,
                self.allow_official_mock_read_host,
            )
            .is_ok()
        } else {
            !self.env.is_prod() && validate_mock_loopback_origin(&self.origin).is_ok()
        };
        if !permitted {
            return Err(LsPostError::PreSend("ls_live_mode_forbidden".to_owned()));
        }
        if !NoRetry::preserves_target(&self.origin, path) {
            return Err(LsPostError::PreSend("ls_invalid_request_target".to_owned()));
        }
        let headers = self
            .build_headers(tr_cd, continuation)
            .map_err(LsPostError::PreSend)?;
        let url = format!("{}{path}", self.origin);
        if deadline.remaining().is_some() {
            self.http_attempts.fetch_add(1, Ordering::Relaxed);
        }
        self.pacer.turn().await;
        let mut response = self
            .http
            .send(deadline, Method::POST, &url, headers, body)
            .await
            .map_err(|err| LsPostError::Transport(classify_http_error(err)))?;
        let status = response.status();
        let resp_headers = response.headers().clone();
        let raw_body = read_body_bounded(&mut response, MAX_RESPONSE_BYTES)
            .await
            .map_err(LsPostError::Transport)?;
        Ok(LsHttpResponse {
            status,
            headers: resp_headers,
            body: raw_body,
        })
    }

    pub(crate) async fn post_write(
        &self,
        path: &str,
        tr_cd: &str,
        body: Vec<u8>,
        deadline: Deadline,
    ) -> Result<LsHttpResponse, LsPostError> {
        self.require_mock_for_write()
            .map_err(|err| LsPostError::PreSend(err.to_string()))?;
        if !matches!(
            (path, tr_cd),
            (LS_KR_ORDER_PATH, LS_KR_ORDER_TR | LS_KR_CANCEL_TR)
                | (LS_US_ORDER_PATH, LS_US_ORDER_TR)
        ) {
            return Err(LsPostError::PreSend(
                "ls_write_endpoint_forbidden".to_owned(),
            ));
        }
        if deadline.remaining().is_none() {
            return Err(LsPostError::PreSend(
                "ls_dispatch_deadline_elapsed".to_owned(),
            ));
        }
        self.post_json(path, tr_cd, body, None, deadline).await
    }

    /// Read-only POST pinned to `LS_READ_ONLY_POST_ENDPOINTS`, HTTP 200, duplicate-free JSON, and
    /// `LS_READ_SUCCESS` (`all-zero`, `COSAQ00102="00136"`, `COSOQ00201="00001"`).
    pub(crate) async fn post_read_object(
        &self,
        path: &str,
        tr_cd: &str,
        body: &Value,
        continuation: Option<&str>,
        deadline: Deadline,
    ) -> Result<(Map<String, Value>, HeaderMap), String> {
        if validate_read_origin_with_mock_opt_in(
            self.env,
            &self.origin,
            self.approved_external_read,
            self.allow_official_mock_read_host,
        )
        .is_err()
        {
            return Err("ls_live_mode_forbidden".to_owned());
        }
        if !is_allowed_ls_read_endpoint(path, tr_cd) {
            return Err("ls_non_readonly_endpoint_forbidden".to_owned());
        }
        let bytes = serde_json::to_vec(body).map_err(|_| "ls_body_serialize_failed".to_owned())?;
        let resp = match self
            .post_json(path, tr_cd, bytes, continuation, deadline)
            .await
        {
            Ok(r) => r,
            Err(LsPostError::PreSend(reason) | LsPostError::Transport(reason)) => {
                return Err(reason);
            }
        };
        if resp.status != StatusCode::OK {
            return Err(format!("ls_http_status_{}", resp.status.as_u16()));
        }
        let obj = parse_json_reject_duplicate_keys(&resp.body)?;
        classify_read_rsp_cd(tr_cd, &obj)?;
        Ok((obj, resp.headers))
    }

    /// Single-page read POST rejecting continuation (`tr_cont == "Y"` or non-empty `tr_cont_key`).
    pub(crate) async fn post_single_page_read(
        &self,
        path: &str,
        tr_cd: &str,
        body: &Value,
        require_headers: bool,
        deadline: Deadline,
    ) -> Result<Map<String, Value>, String> {
        let (obj, headers) = self
            .post_read_object(path, tr_cd, body, None, deadline)
            .await?;
        let tr_cont = single_header_str(&headers, &TR_CONT_HEADER, "tr_cont")?;
        let tr_key = single_header_str(&headers, &TR_CONT_KEY_HEADER, "tr_cont_key")?
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match tr_cont.map(str::trim) {
            Some("N") => {
                if tr_key.is_some() {
                    return Err("ls_contradictory_tr_cont_key_on_end".to_owned());
                }
            }
            Some("Y") => return Err("ls_unexpected_continuation_page".to_owned()),
            Some(_) => return Err("ls_invalid_tr_cont".to_owned()),
            None => {
                if require_headers {
                    return Err("ls_missing_tr_cont_header".to_owned());
                }
                if tr_key.is_some() {
                    return Err("ls_contradictory_tr_cont_key_on_end".to_owned());
                }
            }
        }
        Ok(obj)
    }

    fn build_headers(&self, tr_cd: &str, continuation: Option<&str>) -> Result<HeaderMap, String> {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        let bearer = format!("Bearer {}", self.access_token.expose());
        let auth_val =
            HeaderValue::from_str(&bearer).map_err(|_| "invalid_ls_access_token".to_owned())?;
        headers.insert(AUTHORIZATION, auth_val);
        let tr_val = HeaderValue::from_str(tr_cd).map_err(|_| "invalid_ls_tr_cd".to_owned())?;
        headers.insert(TR_CD_HEADER, tr_val);
        match continuation {
            Some(key) => {
                let key_val = HeaderValue::from_str(key)
                    .map_err(|_| "ls_invalid_tr_cont_key_header".to_owned())?;
                headers.insert(TR_CONT_HEADER, HeaderValue::from_static("Y"));
                headers.insert(TR_CONT_KEY_HEADER, key_val);
            }
            None => {
                headers.insert(TR_CONT_HEADER, HeaderValue::from_static("N"));
                headers.insert(TR_CONT_KEY_HEADER, HeaderValue::from_static(""));
            }
        }
        let mac_val = HeaderValue::from_str(&self.mac_address)
            .map_err(|_| "invalid_ls_mac_address".to_owned())?;
        headers.insert(MAC_ADDRESS_HEADER, mac_val);
        Ok(headers)
    }
}
