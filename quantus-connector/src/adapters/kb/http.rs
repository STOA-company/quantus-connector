//! KB Securities `NoRetry` HTTP transport, read-only TR allowlist, redirect blocking, and `nxt_key` pagination.
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicUsize, Ordering},
};

use qb_http_client::{
    header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE},
    Method, NoRetry, StatusCode,
};
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use serde_json::{json, Map, Value};

use crate::{
    adapters::kb::{
        env::{
            require_kb_mock_env_for_write, validate_header_ip, validate_header_mac,
            validate_kb_read_origin, validate_kb_read_scope, validate_order_date, KbEnv, KbUsVenue,
            MAX_KB_PAGES,
        },
        errors::{classify_kb_envelope, KbEnvelope, KbOrderError},
        http_check::{is_valid_tr_name, validate_credentials},
        json::parse_json_reject_duplicate_keys,
        parse::parse_nonneg_whole,
        types::{KbConfig, KbCredentials},
        wire_limits::check_kb_order_lengths,
    },
    core::{
        classify_http_error, is_clean_text, normalize_origin, read_body_bounded, ConnectorError,
        Mode, Scope, Venue, MAX_RESPONSE_BYTES,
    },
    page::{collect_pages, CollectedPages, Page},
    read_pacer::ReadPacer,
};

const APP_KEY_HEADER: HeaderName = HeaderName::from_static("appkey");
const SAMPLE_KB_TARGET: &str = "/api/v1/ivu10140";

/// Exact allowlist of KB read-only inquiry TRs permitted on `post_read_tr`.
/// Write TRs (`ssam1801`, `ssam1802`, `ssam1806`, `skam2101`, `skam2102`) are structurally excluded.
pub(crate) const KB_READ_ONLY_TRS: &[&str] = &[
    "ivu10140", "gss10030", "ssqm0004", "ssqm1802", "ssqm2952", "ssqm1801", "siqm4900", "ssqm2341",
    "skqm3350", "skqm2106", "spqm2226", "spqm2204",
];

pub(crate) struct KbRawHttpResponse {
    pub(crate) status: StatusCode,
    pub(crate) body: Vec<u8>,
}

pub(crate) struct KbPageSpec<'a> {
    pub(crate) tr: &'a str,
    pub(crate) base_body: &'a Map<String, Value>,
    pub(crate) block_key: &'a str,
    pub(crate) count_key: &'a str,
}

/// One-shot (`NoRetry`) KB B2C REST HTTP transport with strict loopback-only Mock isolation.
pub(crate) struct KbTransport {
    pub(crate) env: KbEnv,
    pub(crate) origin: String,
    pub(crate) bound_account: String,
    credentials: KbCredentials,
    pub(crate) us_venue: Option<KbUsVenue>,
    header_ip: String,
    header_mac: String,
    pub(crate) order_date: Option<String>,
    pub(crate) symbol_map: BTreeMap<String, String>,
    pub(crate) is_integrated: bool,
    pub(crate) allow_overseas: bool,
    pub(crate) kr_holdings_by_identity: bool,
    pub(crate) dry_run: bool,
    pub(crate) max_pages: usize,
    http: NoRetry,
    pacer: ReadPacer,
    approved_external_read: bool,
    http_attempts: AtomicUsize,
}

impl KbTransport {
    pub(crate) fn new(config: KbConfig) -> Result<Self, ConnectorError> {
        Self::new_read(config, false)
    }

    pub(crate) fn new_read(config: KbConfig, approved: bool) -> Result<Self, ConnectorError> {
        // Layer 1: block Prod and any non-loopback origin unless the exact official read
        // host is approved for this read-only handle.
        validate_kb_read_origin(config.env, &config.base_url, approved)?;
        let origin = normalize_origin(&config.base_url, SAMPLE_KB_TARGET)?;
        validate_kb_read_origin(config.env, &origin, approved)?;

        if !is_clean_text(&config.bound_account) {
            return Err(ConnectorError::invalid_config("kb_invalid_bound_account"));
        }
        if config.max_pages == 0 || config.max_pages > MAX_KB_PAGES {
            return Err(ConnectorError::invalid_config("kb_invalid_max_pages"));
        }
        validate_credentials(&config.credentials)?;
        let header_ip = validate_header_ip(&config.header_ip)?;
        let header_mac = validate_header_mac(&config.header_mac)?;
        let order_date = config
            .order_date
            .as_deref()
            .map(validate_order_date)
            .transpose()?;
        let pacer = ReadPacer::new(Venue::Kb, approved && origin.starts_with("https://"));
        let http = NoRetry::new()
            .map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
        Ok(Self {
            env: config.env,
            origin,
            bound_account: config.bound_account,
            credentials: config.credentials,
            us_venue: config.us_venue,
            header_ip,
            header_mac,
            order_date,
            symbol_map: config.symbol_map,
            is_integrated: config.is_integrated,
            allow_overseas: config.allow_overseas,
            kr_holdings_by_identity: config.kr_holdings_by_identity,
            dry_run: config.dry_run,
            max_pages: config.max_pages,
            http,
            pacer,
            approved_external_read: approved,
            http_attempts: AtomicUsize::new(0),
        })
    }

    pub(crate) fn validate_read_scope(&self, scope: &Scope) -> Result<(), ConnectorError> {
        validate_kb_read_scope(
            scope,
            self.env,
            &self.bound_account,
            self.allow_overseas,
            self.approved_external_read,
        )
    }

    pub(crate) fn http_attempts(&self) -> usize {
        self.http_attempts.load(Ordering::Relaxed)
    }

    pub(crate) fn require_mock_for_write(&self) -> Result<(), KbOrderError> {
        require_kb_mock_env_for_write(self.env, &self.origin)
    }

    /// Sends a single read-only inquiry TR POST (`/api/v1/{tr}`) restricted to `KB_READ_ONLY_TRS`.
    pub(crate) async fn post_read_tr(
        &self,
        mode: Mode,
        tr: &str,
        data_body: &Map<String, Value>,
        deadline: Deadline,
    ) -> Result<Map<String, Value>, String> {
        // Layer 4: enforce the read-only TR allowlist before constructing a request.
        if !KB_READ_ONLY_TRS.contains(&tr) {
            return Err("kb_non_readonly_tr_forbidden".to_owned());
        }
        let resp = self
            .post_tr_raw(mode, tr, data_body, deadline, self.approved_external_read)
            .await?;
        if resp.status.is_redirection() {
            return Err("kb_redirect_forbidden".to_owned());
        }
        if resp.status != StatusCode::OK {
            return Err(format!("kb_http_status_{}", resp.status.as_u16()));
        }
        let value = parse_json_reject_duplicate_keys(&resp.body)?;
        match classify_kb_envelope(&value) {
            KbEnvelope::Completed(body) => Ok(body.clone()),
            KbEnvelope::Unknown { reason } => Err(reason),
        }
    }

    /// Sends a single write TR POST (`/api/v1/{tr}`) after enforcing XLSX `_ORDER_LENGTHS`
    /// at the final transport boundary (never truncating, never retrying).
    pub(crate) async fn post_write_tr_raw(
        &self,
        mode: Mode,
        tr: &str,
        data_body: &Map<String, Value>,
        deadline: Deadline,
    ) -> Result<Result<KbRawHttpResponse, String>, KbOrderError> {
        self.require_mock_for_write()?;
        if mode == Mode::Live {
            return Err(KbOrderError::pre_send_rejected("kb_live_mode_forbidden"));
        }
        check_kb_order_lengths(tr, data_body)?;
        Ok(self.post_tr_raw(mode, tr, data_body, deadline, false).await)
    }

    /// Collects all `nxt_key`-paginated rows for a read-only KB TR using `collect_pages`.
    ///
    /// Enforces `grid_cnt` == `block.len()`, cursor cycle detection, `max_pages` cap,
    /// and optional per-page validator hook (e.g. `spqm2226` empty-holdings disguise check).
    pub(crate) async fn collect_kb_pages<C, V>(
        &self,
        mode: Mode,
        spec: KbPageSpec<'_>,
        validate_page: V,
        clock: &C,
        deadline: Deadline,
    ) -> Observed<CollectedPages<Vec<Map<String, Value>>>>
    where
        C: Clock + ?Sized,
        V: Fn(&Map<String, Value>) -> Result<(), String>,
    {
        let validate_ref = &validate_page;
        let tr = spec.tr;
        let base_body = spec.base_body;
        let block_key = spec.block_key;
        let count_key = spec.count_key;
        collect_pages(self.max_pages, |cursor| async move {
            let mut body = base_body.clone();
            body.insert(
                "nxt_key".to_owned(),
                Value::String(cursor.unwrap_or_default()),
            );
            let page_obj = match self.post_read_tr(mode, tr, &body, deadline).await {
                Ok(obj) => obj,
                Err(reason) => return Observed::Unknown { reason },
            };
            if let Err(reason) = validate_ref(&page_obj) {
                return Observed::Unknown { reason };
            }
            let rows = match extract_checked_rows(&page_obj, block_key, count_key) {
                Ok(rows) => rows,
                Err(reason) => return Observed::Unknown { reason },
            };
            let Some(raw_nxt) = page_obj.get("nxt_key").and_then(Value::as_str) else {
                return Observed::Unknown {
                    reason: "kb_missing_nxt_key".to_owned(),
                };
            };
            let trimmed_nxt = raw_nxt.trim();
            let (end, next_cursor) = if trimmed_nxt.is_empty() {
                (true, None)
            } else {
                (false, Some(trimmed_nxt.to_owned()))
            };
            let Ok(observed_at) = clock.now() else {
                return Observed::Unknown {
                    reason: "kb_clock_failure".to_owned(),
                };
            };
            Observed::Known(Page {
                items: vec![rows],
                end,
                next_cursor,
                observed_at,
            })
        })
        .await
    }

    async fn post_tr_raw(
        &self,
        mode: Mode,
        tr: &str,
        data_body: &Map<String, Value>,
        deadline: Deadline,
        approved_read: bool,
    ) -> Result<KbRawHttpResponse, String> {
        // Layer 5: check the origin again before I/O. Only post_read_tr carries approval.
        if mode == Mode::Live
            || validate_kb_read_origin(self.env, &self.origin, approved_read).is_err()
        {
            return Err("kb_live_mode_forbidden".to_owned());
        }
        if !is_valid_tr_name(tr) {
            return Err("kb_invalid_tr_name".to_owned());
        }
        let path = format!("/api/v1/{tr}");
        if !NoRetry::preserves_target(&self.origin, &path) {
            return Err("kb_invalid_request_target".to_owned());
        }
        let headers = self.build_headers()?;
        let envelope = json!({
            "dataHeader": {
                "ipAddr": self.header_ip,
                "macAddr": self.header_mac,
            },
            "dataBody": Value::Object(data_body.clone()),
        });
        let raw_req =
            serde_json::to_vec(&envelope).map_err(|_| "kb_body_serialize_failed".to_owned())?;
        let url = format!("{}{path}", self.origin);
        if deadline.remaining().is_some() {
            self.http_attempts.fetch_add(1, Ordering::Relaxed);
        }
        self.pacer.turn().await;
        let mut response = self
            .http
            .send(deadline, Method::POST, &url, headers, raw_req)
            .await
            .map_err(classify_http_error)?;
        let status = response.status();
        let body = read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await?;
        Ok(KbRawHttpResponse { status, body })
    }

    fn build_headers(&self) -> Result<HeaderMap, String> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let app_key_val = HeaderValue::from_str(self.credentials.app_key.expose())
            .map_err(|_| "kb_invalid_app_key_header".to_owned())?;
        let bearer = format!("bearer {}", self.credentials.token.expose());
        let auth_val =
            HeaderValue::from_str(&bearer).map_err(|_| "kb_invalid_token_header".to_owned())?;
        headers.insert(APP_KEY_HEADER, app_key_val);
        headers.insert(AUTHORIZATION, auth_val);
        Ok(headers)
    }
}

/// Validates a row block array and verifies `whole(data[count_key]) == rows.len()`.
pub(crate) fn extract_checked_rows(
    data: &Map<String, Value>,
    block_key: &str,
    count_key: &str,
) -> Result<Vec<Map<String, Value>>, String> {
    let Some(raw_rows) = data.get(block_key).and_then(Value::as_array) else {
        return Err(format!("kb_missing_block_{block_key}"));
    };
    let mut rows = Vec::with_capacity(raw_rows.len());
    for item in raw_rows {
        let Some(obj) = item.as_object() else {
            return Err(format!("kb_non_object_row_{block_key}"));
        };
        rows.push(obj.clone());
    }
    let expected_cnt = parse_nonneg_whole(data.get(count_key), "kb_invalid_grid_cnt")?;
    let actual_cnt = u64::try_from(rows.len()).map_err(|_| "kb_row_count_overflow".to_owned())?;
    if expected_cnt != actual_cnt {
        return Err("kb_row_count_mismatch".to_owned());
    }
    Ok(rows)
}
