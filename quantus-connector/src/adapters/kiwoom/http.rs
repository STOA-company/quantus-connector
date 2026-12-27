//! Kiwoom `NoRetry` HTTP transport and `cont-yn`/`next-key` pagination collector.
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
    adapters::kiwoom::{
        auth::ValidatedKiwoomAuth,
        env::{
            is_allowed_kiwoom_read_post_endpoint, require_mock_env_for_write,
            validate_kiwoom_read_origin, KiwoomEnv, KiwoomUsVenue, KIWOOM_MAX_PAGES,
        },
        errors::{classify_read_return_code, KiwoomOrderError},
        json::parse_json_reject_duplicate_keys,
        types::{KiwoomConfig, KiwoomPositionQueryType},
    },
    core::{
        classify_http_error, normalize_origin, read_body_bounded, ConnectorError, Venue,
        MAX_RESPONSE_BYTES,
    },
    page::{collect_pages, CollectedPages, Page},
    read_pacer::ReadPacer,
};

const API_ID_HEADER: HeaderName = HeaderName::from_static("api-id");
const CONT_YN_HEADER: HeaderName = HeaderName::from_static("cont-yn");
const NEXT_KEY_HEADER: HeaderName = HeaderName::from_static("next-key");
const SAMPLE_ORIGIN_TARGET: &str = "/api/dostk/stkinfo";

pub(crate) struct KiwoomHttpResponse {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Vec<u8>,
}

pub(crate) struct KiwoomTransport {
    pub(crate) env: KiwoomEnv,
    pub(crate) origin: String,
    auth: ValidatedKiwoomAuth,
    require_expires_dt: bool,
    allow_approved_external_read_hosts: bool,
    approved_external_read: bool,
    pub(crate) us_venue: Option<KiwoomUsVenue>,
    pub(crate) position_query_type: Option<KiwoomPositionQueryType>,
    pub(crate) max_pages: usize,
    http: NoRetry,
    pacer: ReadPacer,
    http_attempts: AtomicUsize,
}

struct KiwoomPostParams<'a> {
    path: &'a str,
    api_id: &'a str,
    body: Vec<u8>,
    continuation: Option<&'a str>,
    now: UtcInstant,
    deadline: Deadline,
}

impl KiwoomTransport {
    pub(crate) fn new(config: KiwoomConfig) -> Result<Self, ConnectorError> {
        Self::new_read(config, false)
    }

    pub(crate) fn new_for_write(config: KiwoomConfig) -> Result<Self, ConnectorError> {
        Self::build(config, true, false, false)
    }

    /// Read-only handle. `approved` opens the pinned production origin for allowlisted reads.
    pub(crate) fn new_read(config: KiwoomConfig, approved: bool) -> Result<Self, ConnectorError> {
        let allow_external = config.allow_approved_external_read_hosts;
        Self::build(config, false, allow_external, approved)
    }

    fn build(
        config: KiwoomConfig,
        require_expires_dt: bool,
        allow_approved_external_read_hosts: bool,
        approved: bool,
    ) -> Result<Self, ConnectorError> {
        let raw_origin = config
            .base_url
            .as_deref()
            .unwrap_or_else(|| config.env.base_url());
        let check = |origin: &str| {
            validate_kiwoom_read_origin(
                config.env,
                origin,
                allow_approved_external_read_hosts,
                approved,
            )
        };
        check(raw_origin)?;
        let origin = normalize_origin(raw_origin, SAMPLE_ORIGIN_TARGET)?;
        check(&origin)?;
        if config.max_pages == 0 || config.max_pages > KIWOOM_MAX_PAGES {
            return Err(ConnectorError::invalid_config("invalid_kiwoom_max_pages"));
        }
        let auth = ValidatedKiwoomAuth::from_credentials(&config.credentials)?;
        if require_expires_dt {
            auth.require_expires_dt()
                .map_err(ConnectorError::invalid_config)?;
        }
        let pacer = ReadPacer::new(Venue::Kiwoom, approved && origin.starts_with("https://"));
        let http = NoRetry::new()
            .map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
        Ok(Self {
            env: config.env,
            origin,
            auth,
            require_expires_dt,
            allow_approved_external_read_hosts,
            approved_external_read: approved,
            us_venue: config.us_venue,
            position_query_type: config.position_query_type,
            max_pages: config.max_pages,
            http,
            pacer,
            http_attempts: AtomicUsize::new(0),
        })
    }

    pub(crate) fn http_attempts(&self) -> usize {
        self.http_attempts.load(Ordering::Relaxed)
    }

    pub(crate) fn check_token_valid(&self, now: UtcInstant) -> Result<(), &'static str> {
        if self.require_expires_dt {
            self.auth.require_expires_dt()?;
        }
        self.auth.check_not_expiring(now)
    }

    pub(crate) fn require_mock_for_write(&self) -> Result<(), KiwoomOrderError> {
        require_mock_env_for_write(self.env, &self.origin)
    }

    pub(crate) async fn post_json_raw(
        &self,
        path: &str,
        api_id: &str,
        body: Vec<u8>,
        continuation: Option<&str>,
        now: UtcInstant,
        deadline: Deadline,
    ) -> Result<KiwoomHttpResponse, String> {
        let params = KiwoomPostParams {
            path,
            api_id,
            body,
            continuation,
            now,
            deadline,
        };
        self.post_json_inner(params, false, false).await
    }

    async fn post_json_inner(
        &self,
        params: KiwoomPostParams<'_>,
        allow_external_read: bool,
        approved: bool,
    ) -> Result<KiwoomHttpResponse, String> {
        if validate_kiwoom_read_origin(self.env, &self.origin, allow_external_read, approved)
            .is_err()
        {
            return Err("kiwoom_live_mode_forbidden".to_owned());
        }
        if (allow_external_read || approved)
            && !is_allowed_kiwoom_read_post_endpoint(params.path, params.api_id)
        {
            return Err("kiwoom_non_readonly_post_path_forbidden".to_owned());
        }
        self.check_token_valid(params.now).map_err(str::to_owned)?;
        if !NoRetry::preserves_target(&self.origin, params.path) {
            return Err("kiwoom_invalid_request_target".to_owned());
        }
        let headers = self.build_headers(params.api_id, params.continuation)?;
        let url = format!("{}{}", self.origin, params.path);
        self.http_attempts.fetch_add(1, Ordering::Relaxed);
        self.pacer.turn().await;
        let mut response = self
            .http
            .send(params.deadline, Method::POST, &url, headers, params.body)
            .await
            .map_err(classify_http_error)?;
        let status = response.status();
        let resp_headers = response.headers().clone();
        let raw_body = read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await?;
        Ok(KiwoomHttpResponse {
            status,
            headers: resp_headers,
            body: raw_body,
        })
    }

    /// Single-page read POST pinned to Kiwoom's explicit read-only `(path, api-id)` allowlist
    /// (`KIWOOM_READ_ONLY_POST_PATHS` / `KIWOOM_READ_ONLY_POST_ENDPOINTS`). Order/cancel paths
    /// (`/api/dostk/ordr`, `/api/dostk/order`, `/api/us/ordr`), token paths, and write TR codes
    /// are rejected with 0-HTTP before dispatch on both mock and opted-in external read hosts.
    pub(crate) async fn post_read_object(
        &self,
        path: &str,
        api_id: &str,
        body: &Value,
        continuation: Option<&str>,
        now: UtcInstant,
        deadline: Deadline,
    ) -> Result<(Map<String, Value>, HeaderMap), String> {
        if !is_allowed_kiwoom_read_post_endpoint(path, api_id) {
            return Err("kiwoom_non_readonly_post_path_forbidden".to_owned());
        }
        let bytes =
            serde_json::to_vec(body).map_err(|_| "kiwoom_body_serialize_failed".to_owned())?;
        let params = KiwoomPostParams {
            path,
            api_id,
            body: bytes,
            continuation,
            now,
            deadline,
        };
        let resp = self
            .post_json_inner(
                params,
                self.allow_approved_external_read_hosts,
                self.approved_external_read,
            )
            .await?;
        if resp.status != StatusCode::OK {
            return Err(format!("kiwoom_http_status_{}", resp.status.as_u16()));
        }
        let obj = parse_json_reject_duplicate_keys(&resp.body)?;
        classify_read_return_code(&obj)?;
        Ok((obj, resp.headers))
    }

    pub(crate) async fn collect_list_rows<C: Clock + ?Sized>(
        &self,
        path: &str,
        api_id: &str,
        body: &Value,
        list_key: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Observed<CollectedPages<Value>> {
        collect_pages(self.max_pages, |cursor| async move {
            let Ok(now) = clock.now() else {
                return Observed::Unknown {
                    reason: "kiwoom_clock_failure".to_owned(),
                };
            };
            let (obj, headers) = match self
                .post_read_object(path, api_id, body, cursor.as_deref(), now, deadline)
                .await
            {
                Ok(pair) => pair,
                Err(reason) => return Observed::Unknown { reason },
            };
            let Some(rows) = obj.get(list_key).and_then(Value::as_array) else {
                return Observed::Unknown {
                    reason: format!("kiwoom_missing_list_{list_key}"),
                };
            };
            let (end, next_cursor) = match parse_continuation_headers(&headers) {
                Ok(pair) => pair,
                Err(reason) => return Observed::Unknown { reason },
            };
            let Ok(observed_at) = clock.now() else {
                return Observed::Unknown {
                    reason: "kiwoom_clock_failure".to_owned(),
                };
            };
            Observed::Known(Page {
                items: rows.clone(),
                end,
                next_cursor,
                observed_at,
            })
        })
        .await
    }

    fn build_headers(&self, api_id: &str, continuation: Option<&str>) -> Result<HeaderMap, String> {
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
        let auth_val = self.auth.authorization_header().map_err(str::to_owned)?;
        let api_val =
            HeaderValue::from_str(api_id).map_err(|_| "kiwoom_invalid_api_id_header".to_owned())?;
        headers.insert(AUTHORIZATION, auth_val);
        headers.insert(API_ID_HEADER, api_val);
        if let Some(next_key) = continuation {
            let key_val = HeaderValue::from_str(next_key)
                .map_err(|_| "kiwoom_invalid_next_key_header".to_owned())?;
            headers.insert(CONT_YN_HEADER, HeaderValue::from_static("Y"));
            headers.insert(NEXT_KEY_HEADER, key_val);
        }
        Ok(headers)
    }
}

pub(crate) fn parse_continuation_headers(
    headers: &HeaderMap,
) -> Result<(bool, Option<String>), String> {
    let cont_yn = single_header_str(headers, &CONT_YN_HEADER, "cont_yn")?
        .ok_or_else(|| "kiwoom_missing_cont_yn".to_owned())?;
    let next_key = single_header_str(headers, &NEXT_KEY_HEADER, "next_key")?;
    match cont_yn.trim() {
        "N" => Ok((true, None)),
        "Y" => {
            let key = next_key
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .ok_or_else(|| "kiwoom_missing_next_key".to_owned())?;
            Ok((false, Some(key.to_owned())))
        }
        _ => Err("kiwoom_invalid_cont_yn".to_owned()),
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
        return Err(format!("kiwoom_duplicate_{label}_header"));
    }
    first
        .to_str()
        .map(Some)
        .map_err(|_| format!("kiwoom_invalid_{label}_header"))
}
