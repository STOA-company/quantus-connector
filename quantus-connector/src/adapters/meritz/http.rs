//! Meritz `NoRetry` HTTP transport, read-only GET path allowlist, and `tr_cont`/`tr_cont_key` paging.
use std::sync::atomic::{AtomicUsize, Ordering};

use qb_http_client::{
    header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE},
    Method, NoRetry, StatusCode,
};
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed,
};
use serde_json::{Map, Value};

use crate::{
    adapters::meritz::{
        auth::ValidatedMeritzAuth,
        env::{
            is_allowed_meritz_read_path, reject_virtual_account, require_loopback_origin,
            require_mock_loopback_for_write, MeritzEnv, MeritzUsVenue, MERITZ_MAX_PAGES,
        },
        errors::classify_meritz_read,
        http_rows::{build_query_target, merge_page_rows, parse_meritz_continuation},
        json::parse_json_reject_duplicate_keys,
        read_origin::validate_meritz_read_origin,
        types::MeritzConfig,
        write_errors::MeritzOrderError,
    },
    core::{
        classify_http_error, is_clean_text, normalize_origin, read_body_bounded, ConnectorError,
        Scope, MAX_RESPONSE_BYTES,
    },
    page::{collect_pages, Page},
};

pub(crate) use crate::adapters::meritz::http_rows::extract_data_rows;

const MAC_ADDRESS_HEADER: HeaderName = HeaderName::from_static("mac_address");
const SAMPLE_ORIGIN_TARGET: &str = "/accounts/v1/me/deposit";

pub(crate) struct MeritzHttpResponse {
    pub(crate) status: StatusCode,
    pub(crate) body: Vec<u8>,
}

pub(crate) struct MeritzPagedRows {
    pub(crate) rows: Vec<Map<String, Value>>,
    pub(crate) pages_fetched: usize,
    pub(crate) last_observed_at: UtcInstant,
}

pub(crate) struct MeritzTransport {
    pub(crate) env: MeritzEnv,
    pub(crate) origin: String,
    pub(crate) virtual_account: bool,
    pub(crate) spec_verified: bool,
    pub(crate) allow_live_orders: bool,
    pub(crate) dry_run: bool,
    pub(crate) allow_overseas: bool,
    pub(crate) us_venue: Option<MeritzUsVenue>,
    pub(crate) bound_account: Option<String>,
    pub(crate) max_pages: usize,
    auth: ValidatedMeritzAuth,
    http: NoRetry,
    approved_external_read: bool,
    http_attempts: AtomicUsize,
}

impl MeritzTransport {
    pub(crate) fn new(config: MeritzConfig) -> Result<Self, ConnectorError> {
        Self::new_read(config, false)
    }

    pub(crate) fn new_read(config: MeritzConfig, approved: bool) -> Result<Self, ConnectorError> {
        reject_virtual_account(config.virtual_account)?;
        validate_meritz_read_origin(config.env, &config.base_url, approved)?;
        let origin = normalize_origin(&config.base_url, SAMPLE_ORIGIN_TARGET)?;
        validate_meritz_read_origin(config.env, &origin, approved)?;
        if config.max_pages == 0 || config.max_pages > MERITZ_MAX_PAGES {
            return Err(ConnectorError::invalid_config("invalid_meritz_max_pages"));
        }
        if let Some(acct) = &config.bound_account {
            if !is_clean_text(acct) {
                return Err(ConnectorError::invalid_config(
                    "meritz_invalid_bound_account",
                ));
            }
        }
        let auth = ValidatedMeritzAuth::from_credentials(&config.credentials)?;
        let http = NoRetry::new()
            .map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
        Ok(Self {
            env: config.env,
            origin,
            virtual_account: config.virtual_account,
            spec_verified: config.spec_verified,
            allow_live_orders: config.allow_live_orders,
            dry_run: config.dry_run,
            allow_overseas: config.allow_overseas,
            us_venue: config.us_venue,
            bound_account: config.bound_account,
            max_pages: config.max_pages,
            auth,
            http,
            approved_external_read: approved,
            http_attempts: AtomicUsize::new(0),
        })
    }

    pub(crate) fn http_attempts(&self) -> usize {
        self.http_attempts.load(Ordering::Relaxed)
    }

    pub(crate) fn check_bound_account(&self, scope: &Scope) -> Result<(), String> {
        match self.bound_account.as_deref() {
            Some(bound) if !bound.is_empty() && bound == scope.account_ref => Ok(()),
            _ => Err("meritz_account_ref_mismatch".to_owned()),
        }
    }

    pub(crate) fn check_token_valid(&self, now: UtcInstant) -> Result<(), &'static str> {
        self.auth.check_not_expiring(now)
    }

    pub(crate) fn require_mock_for_write(&self) -> Result<(), MeritzOrderError> {
        require_mock_loopback_for_write(self.env, self.virtual_account, &self.origin)
    }

    /// Executes a single read-only GET pinned to `MERITZ_READ_ONLY_GET_PATHS` with body-first checks.
    pub(crate) async fn get_read_object(
        &self,
        path: &str,
        params: &[(&str, String)],
        now: UtcInstant,
        deadline: Deadline,
    ) -> Result<Map<String, Value>, String> {
        if !is_allowed_meritz_read_path(path) {
            return Err("meritz_non_readonly_path_forbidden".to_owned());
        }
        if self.virtual_account
            || validate_meritz_read_origin(self.env, &self.origin, self.approved_external_read)
                .is_err()
        {
            return Err("meritz_live_mode_blocked".to_owned());
        }
        self.check_token_valid(now).map_err(str::to_owned)?;
        let target = build_query_target(path, params);
        if !NoRetry::preserves_target(&self.origin, &target) {
            return Err("meritz_invalid_request_target".to_owned());
        }
        let headers = self.build_headers(false)?;
        let url = format!("{}{target}", self.origin);
        if deadline.remaining().is_some() {
            self.http_attempts.fetch_add(1, Ordering::Relaxed);
        }
        let mut response = self
            .http
            .send(deadline, Method::GET, &url, headers, Vec::new())
            .await
            .map_err(classify_http_error)?;
        let status = response.status();
        // A proxy may reject a bearer without returning the broker's JSON.
        // Preserve the HTTP auth verdict for the read-only refresh policy.
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            return Err(format!("meritz_unexpected_http_status_{}", status.as_u16()));
        }
        let raw_body = read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await?;
        let obj = parse_json_reject_duplicate_keys(&raw_body)?;
        classify_meritz_read(status, path, &obj)?;
        Ok(obj)
    }

    /// Collects every `tr_cont` / `tr_cont_key` page up to `self.max_pages`, preserving `tr_cont_key`
    /// byte-for-byte (including trailing spaces) via RFC 3986 percent-encoding.
    pub(crate) async fn collect_paged_rows<C: Clock + ?Sized>(
        &self,
        path: &str,
        base_params: &[(&str, String)],
        dedup_keys: Option<&[&str]>,
        clock: &C,
        deadline: Deadline,
    ) -> Observed<MeritzPagedRows> {
        let collected = collect_pages(self.max_pages, |cursor| async move {
            let Ok(now) = clock.now() else {
                return Observed::Unknown {
                    reason: "meritz_clock_failure".to_owned(),
                };
            };
            let mut query: Vec<(&str, String)> = base_params.to_vec();
            if let Some(key) = cursor {
                query.push(("tr_cont", "1".to_owned()));
                query.push(("tr_cont_key", key));
            }
            let obj = match self.get_read_object(path, &query, now, deadline).await {
                Ok(map) => map,
                Err(reason) => return Observed::Unknown { reason },
            };
            // Missing data or continuation is not proof of an empty terminal
            // page. Both holdings and open sells feed KR sellable quantities.
            if self.env.is_prod()
                && matches!(
                    path,
                    "/accounts/v1/me/holdings" | "/trading/v1/orders/history"
                )
                && !super::http_rows::complete_kr_page(&obj, path == "/accounts/v1/me/holdings")
            {
                return Observed::Unknown {
                    reason: "meritz_incomplete_kr_page".to_owned(),
                };
            }
            let rows = match extract_data_rows(&obj) {
                Ok(rows) => rows,
                Err(reason) => return Observed::Unknown { reason },
            };
            let (end, next_cursor) = match parse_meritz_continuation(&obj) {
                Ok(pair) => pair,
                Err(reason) => return Observed::Unknown { reason },
            };
            // `5762` means more rows follow, so an absent continuation flag is a truncated list.
            if end
                && obj.get("tr_cont").is_none_or(Value::is_null)
                && obj.get("rsp_cd").and_then(Value::as_str) == Some("5762")
            {
                return Observed::Unknown {
                    reason: "meritz_truncated_page_without_tr_cont".to_owned(),
                };
            }
            let Ok(observed_at) = clock.now() else {
                return Observed::Unknown {
                    reason: "meritz_clock_failure".to_owned(),
                };
            };
            Observed::Known(Page {
                items: vec![rows],
                end,
                next_cursor,
                observed_at,
            })
        })
        .await;

        let pages = match collected {
            Observed::Known(p) => p,
            Observed::Unknown { reason } => return Observed::Unknown { reason },
        };
        let rows = match merge_page_rows(pages.items, dedup_keys) {
            Ok(merged) => merged,
            Err(reason) => return Observed::Unknown { reason },
        };
        Observed::Known(MeritzPagedRows {
            rows,
            pages_fetched: pages.pages_fetched,
            last_observed_at: pages.last_observed_at,
        })
    }

    /// Executes a single write POST through `NoRetry` (0 retries, 0 redirects).
    pub(crate) async fn post_write_raw(
        &self,
        path: &str,
        body: Vec<u8>,
        now: UtcInstant,
        deadline: Deadline,
    ) -> Result<MeritzHttpResponse, String> {
        if self.virtual_account
            || self.env.is_prod()
            || require_loopback_origin(&self.origin).is_err()
        {
            return Err("meritz_live_mode_blocked".to_owned());
        }
        self.check_token_valid(now).map_err(str::to_owned)?;
        if !NoRetry::preserves_target(&self.origin, path) {
            return Err("meritz_invalid_request_target".to_owned());
        }
        let headers = self.build_headers(true)?;
        let url = format!("{}{path}", self.origin);
        if deadline.remaining().is_some() {
            self.http_attempts.fetch_add(1, Ordering::Relaxed);
        }
        let mut response = self
            .http
            .send(deadline, Method::POST, &url, headers, body)
            .await
            .map_err(classify_http_error)?;
        let status = response.status();
        let raw_body = read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await?;
        Ok(MeritzHttpResponse {
            status,
            body: raw_body,
        })
    }

    fn build_headers(&self, with_json_body: bool) -> Result<HeaderMap, String> {
        let mut headers = HeaderMap::new();
        let auth_val = self.auth.authorization_header().map_err(str::to_owned)?;
        headers.insert(AUTHORIZATION, auth_val);
        headers.insert(MAC_ADDRESS_HEADER, self.auth.mac_header());
        if with_json_body {
            headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        Ok(headers)
    }
}
