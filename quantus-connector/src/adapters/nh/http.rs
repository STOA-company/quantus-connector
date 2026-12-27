//! NH read-only `NoRetry` HTTP transport, 2-layer loopback guards, and strict `cts_flag`/`cts` pagination.
use std::{
    fmt,
    sync::atomic::{AtomicUsize, Ordering},
};

use qb_http_client::{
    header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE},
    Method, NoRetry, StatusCode,
};
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed, Secret,
};
use serde::Serialize;

use crate::{
    adapters::nh::{
        auth::ValidatedNhAuth,
        env::{
            is_allowed_nh_read_post_path, validate_acct_type_for_env, validate_prod_acct_type,
            NhBrand, NhEnv, NhKrVenue, NH_MAX_BALANCE_PAGES,
        },
        errors::{classify_read_envelope, NH_CONTINUATION_CODES},
        http_paging::{parse_continuation_state, parse_cts_flag, CTS_FLAG_HEADER, CTS_HEADER},
        http_write::NhPostError,
        json::{parse_json_reject_duplicate_keys, NhJsonObject},
        mock_origin::{is_permitted_post_target, validate_nh_read_origins_with_mock_opt_in},
        types::NhConfig,
    },
    core::{
        classify_http_error, is_clean_text, normalize_origin, read_body_bounded, ConnectorError,
        Scope, Venue, MAX_RESPONSE_BYTES,
    },
    page::{collect_pages, CollectedPages, Page},
    read_pacer::ReadPacer,
};

#[derive(Serialize)]
struct NhRequestEnvelope<'a, T: ?Sized> {
    #[serde(rename = "Input_0")]
    input_0: &'a T,
}

const X_CLIENT_ID_HEADER: HeaderName = HeaderName::from_static("x-client-id");
const SAMPLE_ORIGIN_TARGET: &str = "/krstock/quote/v1/currentPrice";

pub(super) struct NhHttpResponse {
    pub(super) status: StatusCode,
    headers: HeaderMap,
    pub(super) body: Vec<u8>,
}

/// Single-attempt (`NoRetry`) read-only NH HTTP transport with redacted secrets and loopback-only allowlist.
pub(crate) struct NhTransport {
    pub(super) env: NhEnv,
    pub(super) brand: NhBrand,
    pub(super) origin: String,
    pub(super) auth_origin: String,
    account_no: Secret<String>,
    bound_account_ref: Option<String>,
    pub(crate) acct_type: String,
    pub(crate) kr_venue: NhKrVenue,
    pub(super) dry_run: bool,
    pub(crate) allow_overseas: bool,
    max_pages: usize,
    pub(super) auth: ValidatedNhAuth,
    http: NoRetry,
    pacer: ReadPacer,
    approved_external_read: bool,
    pub(super) allow_official_mock_server: bool,
    http_attempts: AtomicUsize,
}

impl fmt::Debug for NhTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NhTransport")
            .field("env", &self.env)
            .field("origin", &self.origin)
            .field("auth_origin", &self.auth_origin)
            .field("account_no", &"[REDACTED]")
            .field(
                "bound_account_ref",
                &self.bound_account_ref.as_ref().map(|_| "[REDACTED]"),
            )
            .field("acct_type", &self.acct_type)
            .field("kr_venue", &self.kr_venue)
            .field("dry_run", &self.dry_run)
            .field("allow_overseas", &self.allow_overseas)
            .field("max_pages", &self.max_pages)
            .finish()
    }
}

impl NhTransport {
    /// Layer 1 construction guard: strictly blocks `Prod`, non-loopback hosts, and `acct_type != "03"`.
    pub(crate) fn new(config: NhConfig) -> Result<Self, ConnectorError> {
        Self::new_read(config, false)
    }

    pub(crate) fn new_read(config: NhConfig, approved: bool) -> Result<Self, ConnectorError> {
        let origin = normalize_origin(&config.base_url, SAMPLE_ORIGIN_TARGET)?;
        let auth_origin = config.auth_base_url.as_deref().map_or_else(
            || Ok(origin.clone()),
            |raw| normalize_origin(raw, SAMPLE_ORIGIN_TARGET),
        )?;
        validate_nh_read_origins_with_mock_opt_in(
            config.env,
            config.brand,
            &origin,
            &auth_origin,
            approved,
            config.allow_official_mock_server,
        )?;
        if config.env.is_prod() {
            validate_prod_acct_type(&config.acct_type)?;
        } else {
            validate_acct_type_for_env(config.env, &config.acct_type)?;
        }
        let acct = config.account_no.expose();
        if acct.trim().is_empty()
            || acct.trim() != acct
            || acct.len() > 32
            || !acct.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(ConnectorError::invalid_config("nh_invalid_account_no"));
        }
        if let Some(ref bound) = config.bound_account_ref {
            if !is_clean_text(bound) {
                return Err(ConnectorError::invalid_config(
                    "nh_invalid_bound_account_ref",
                ));
            }
        }
        if config.max_pages == 0 || config.max_pages > NH_MAX_BALANCE_PAGES {
            return Err(ConnectorError::invalid_config("invalid_nh_max_pages"));
        }
        let auth = ValidatedNhAuth::from_credentials(&config.credentials)?;
        let pacer = ReadPacer::new(Venue::Nh, approved && origin.starts_with("https://"));
        let http = NoRetry::new()
            .map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
        Ok(Self {
            env: config.env,
            brand: config.brand,
            origin,
            auth_origin,
            account_no: config.account_no,
            bound_account_ref: config.bound_account_ref,
            acct_type: config.acct_type,
            kr_venue: config.kr_venue,
            dry_run: config.dry_run,
            allow_overseas: config.allow_overseas,
            max_pages: config.max_pages,
            auth,
            http,
            pacer,
            approved_external_read: approved,
            allow_official_mock_server: config.allow_official_mock_server,
            http_attempts: AtomicUsize::new(0),
        })
    }

    pub(crate) fn http_attempts(&self) -> usize {
        self.http_attempts.load(Ordering::Relaxed)
    }

    pub(crate) fn account_no(&self) -> &str {
        self.account_no.expose()
    }

    /// Rejects account-scoped reads whose `scope.account_ref` does not match NH's configured account.
    pub(crate) fn check_account_ref(&self, scope: &Scope) -> Result<(), String> {
        let expected = self
            .bound_account_ref
            .as_deref()
            .unwrap_or_else(|| self.account_no.expose());
        if scope.account_ref != expected {
            return Err("nh_account_ref_mismatch".to_owned());
        }
        Ok(())
    }

    /// Single-page read POST pinned to `NH_READ_ONLY_POST_PATHS` rejecting unexpected continuation.
    pub(crate) async fn post_single_read<T: Serialize + ?Sized>(
        &self,
        use_auth_origin: bool,
        path: &str,
        input_0: &T,
        now: UtcInstant,
        deadline: Deadline,
    ) -> Result<(NhJsonObject, String), String> {
        let (obj, headers, rsp_cd) = self
            .post_read_envelope(use_auth_origin, path, input_0, None, now, deadline)
            .await?;
        let flag = parse_cts_flag(&headers)?;
        if !matches!(flag, None | Some("N")) || NH_CONTINUATION_CODES.contains(&rsp_cd.as_str()) {
            return Err("nh_unexpected_continuation_page".to_owned());
        }
        Ok((obj, rsp_cd))
    }

    /// Paginated read collector enforcing `cts_flag`/`cts` termination, cycle rejection, and `max_pages`.
    pub(crate) async fn collect_paginated_pages<C: Clock + ?Sized, T: Serialize + ?Sized>(
        &self,
        use_auth_origin: bool,
        path: &str,
        input_0: &T,
        clock: &C,
        deadline: Deadline,
    ) -> Observed<CollectedPages<(NhJsonObject, String)>> {
        self.collect_pages_checked(use_auth_origin, path, input_0, clock, deadline, false)
            .await
    }

    pub(super) async fn collect_pages_checked<C: Clock + ?Sized, T: Serialize + ?Sized>(
        &self,
        use_auth_origin: bool,
        path: &str,
        input_0: &T,
        clock: &C,
        deadline: Deadline,
        require_explicit_end: bool,
    ) -> Observed<CollectedPages<(NhJsonObject, String)>> {
        collect_pages(self.max_pages, |cursor| async move {
            let Ok(now) = clock.now() else {
                return Observed::Unknown {
                    reason: "nh_clock_failure".to_owned(),
                };
            };
            let (obj, headers, rsp_cd) = match self
                .post_read_envelope(
                    use_auth_origin,
                    path,
                    input_0,
                    cursor.as_deref(),
                    now,
                    deadline,
                )
                .await
            {
                Ok(triple) => triple,
                Err(reason) => return Observed::Unknown { reason },
            };
            let (end, next_cursor) = match parse_continuation_state(&headers, &rsp_cd) {
                Ok(pair) => pair,
                Err(reason) => return Observed::Unknown { reason },
            };
            if require_explicit_end
                && end
                && (parse_cts_flag(&headers) != Ok(Some("N"))
                    || headers
                        .get_all(&CTS_HEADER)
                        .iter()
                        .any(|value| !value.as_bytes().is_empty()))
            {
                return Observed::Unknown {
                    reason: "nh_daily_end_unverified".to_owned(),
                };
            }
            Observed::Known(Page {
                items: vec![(obj, rsp_cd)],
                end,
                next_cursor,
                observed_at: now,
            })
        })
        .await
    }

    async fn post_read_envelope<T: Serialize + ?Sized>(
        &self,
        use_auth_origin: bool,
        path: &str,
        input_0: &T,
        cts: Option<&str>,
        now: UtcInstant,
        deadline: Deadline,
    ) -> Result<(NhJsonObject, HeaderMap, String), String> {
        if !is_allowed_nh_read_post_path(path) {
            return Err("nh_non_readonly_post_path_forbidden".to_owned());
        }
        if let Err(reason) = self.auth.check_not_expiring(now) {
            return Err(reason.to_owned());
        }
        let body = serde_json::to_vec(&NhRequestEnvelope { input_0 })
            .map_err(|_| "nh_body_serialize_failed".to_owned())?;
        let target_origin = if use_auth_origin {
            &self.auth_origin
        } else {
            &self.origin
        };
        let resp = self
            .post_raw(target_origin, path, body, cts, deadline)
            .await
            .map_err(NhPostError::into_reason)?;
        if resp.status.is_redirection() {
            return Err("nh_redirect_refused".to_owned());
        }
        if resp.status == StatusCode::UNAUTHORIZED {
            return Err("nh_token_rejected".to_owned());
        }
        if resp.status == StatusCode::TOO_MANY_REQUESTS {
            return Err("nh_read_rate_limited".to_owned());
        }
        if resp.status != StatusCode::OK {
            return Err(format!("nh_http_status_{}", resp.status.as_u16()));
        }
        let obj = parse_json_reject_duplicate_keys(&resp.body)?;
        let rsp_cd = classify_read_envelope(&obj)?;
        Ok((obj, resp.headers, rsp_cd))
    }

    /// Layer 2 pre-dispatch guard: re-checks mock env, loopback host, target preservation, 0 redirects.
    pub(super) async fn post_raw(
        &self,
        target_origin: &str,
        path: &str,
        body: Vec<u8>,
        cts: Option<&str>,
        deadline: Deadline,
    ) -> Result<NhHttpResponse, NhPostError> {
        if !is_permitted_post_target(
            self.env,
            self.brand,
            target_origin,
            path,
            self.approved_external_read,
            self.allow_official_mock_server,
        ) {
            return Err(NhPostError::PreSend("nh_live_mode_forbidden".to_owned()));
        }
        if !NoRetry::preserves_target(target_origin, path) {
            return Err(NhPostError::PreSend("nh_invalid_request_target".to_owned()));
        }
        let headers = self.build_headers(cts).map_err(NhPostError::PreSend)?;
        let url = format!("{target_origin}{path}");
        if deadline.remaining().is_some() {
            self.http_attempts.fetch_add(1, Ordering::Relaxed);
        }
        self.pacer.turn().await;
        let mut response = self
            .http
            .send(deadline, Method::POST, &url, headers, body)
            .await
            .map_err(|err| NhPostError::Transport(classify_http_error(err)))?;
        let status = response.status();
        let resp_headers = response.headers().clone();
        let raw_body = read_body_bounded(&mut response, MAX_RESPONSE_BYTES)
            .await
            .map_err(NhPostError::Transport)?;
        Ok(NhHttpResponse {
            status,
            headers: resp_headers,
            body: raw_body,
        })
    }

    fn build_headers(&self, cts: Option<&str>) -> Result<HeaderMap, String> {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=UTF-8"),
        );
        headers.insert(
            AUTHORIZATION,
            self.auth.authorization_header().map_err(str::to_owned)?,
        );
        headers.insert(
            X_CLIENT_ID_HEADER,
            self.auth.client_id_header().map_err(str::to_owned)?,
        );
        if let Some(cursor) = cts {
            let val =
                HeaderValue::from_str(cursor).map_err(|_| "nh_invalid_cts_header".to_owned())?;
            headers.insert(CTS_HEADER, val);
            headers.insert(CTS_FLAG_HEADER, HeaderValue::from_static("Y"));
        }
        Ok(headers)
    }
}
