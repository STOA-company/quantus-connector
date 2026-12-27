//! Saxo OpenAPI `NoRetry` HTTP transport with bounded OData pagination and single-shot writes.
use std::collections::{BTreeMap, BTreeSet};

use qb_http_client::{
    header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE},
    Method, NoRetry,
};
use qb_types::time::{Clock, Deadline};
use serde_json::{Map, Value};

use crate::{
    adapters::{
        digitalx::json::parse_strict_json,
        saxo::{
            auth::{RefreshFailure, SaxoAuthState},
            env::{
                parse_saxo_read_base, parse_saxo_token_url, parse_saxo_write_base,
                reject_saxo_live_mode, reject_saxo_paper_network, SAXO_SIM_BASE_URL,
                SAXO_SIM_TOKEN_URL,
            },
            reject_codes::{
                is_failed_reply, saxo_classify_write_failure, SaxoRejectKind, SaxoWriteFailure,
            },
            types::{SaxoAssetType, SaxoConfig, SaxoInstrument, SaxoMarket, SaxoTokenState},
        },
    },
    core::{read_body_bounded, ConnectorError, Mode, MAX_RESPONSE_BYTES},
};

pub(crate) struct SaxoReply {
    pub(crate) status: u16,
    pub(crate) body: Option<Value>,
}

pub(crate) struct SaxoTransport {
    pub(crate) mode: Mode,
    pub(crate) origin: String,
    pub(crate) base_path: String,
    pub(crate) auth: SaxoAuthState,
    pub(crate) markets: Vec<SaxoMarket>,
    pub(crate) asset_types: Vec<SaxoAssetType>,
    pub(crate) symbol_map: BTreeMap<String, SaxoInstrument>,
    pub(crate) by_uic: BTreeMap<(i64, SaxoAssetType), String>,
    pub(crate) page_size: usize,
    pub(crate) max_pages: usize,
    http: NoRetry,
}

impl SaxoTransport {
    pub(crate) fn new_for_read_only(config: SaxoConfig) -> Result<Self, ConnectorError> {
        let allow_ext = config.allow_approved_external_read_hosts;
        Self::build(config, allow_ext, false)
    }

    pub(crate) fn new_for_write(config: SaxoConfig) -> Result<Self, ConnectorError> {
        Self::build(config, false, true)
    }

    fn build(
        config: SaxoConfig,
        allow_external_reads: bool,
        for_write: bool,
    ) -> Result<Self, ConnectorError> {
        if config.markets.is_empty() {
            return Err(ConnectorError::invalid_config("saxo_empty_markets"));
        }
        if config.page_size == 0 || config.max_pages == 0 {
            return Err(ConnectorError::invalid_config("saxo_invalid_pagination"));
        }
        reject_saxo_live_mode(config.mode)?;
        let (origin, base_path, token_origin, token_path) = if config.mode == Mode::Paper {
            (String::new(), String::new(), String::new(), String::new())
        } else {
            let (orig, bp) = if for_write {
                parse_saxo_write_base(config.mode, &config.base_url)?
            } else {
                parse_saxo_read_base(config.mode, &config.base_url, allow_external_reads)?
            };
            let default_tok = if config.base_url.trim_end_matches('/') == SAXO_SIM_BASE_URL {
                SAXO_SIM_TOKEN_URL.to_owned()
            } else {
                format!("{orig}{bp}/token")
            };
            let tok_raw = config.token_url.as_deref().unwrap_or(&default_tok);
            let (to, tp) = parse_saxo_token_url(tok_raw, allow_external_reads && !for_write)?;
            (orig, bp, to, tp)
        };
        let auth = SaxoAuthState::new(config.credentials, token_origin, token_path)?;
        let mut by_uic = BTreeMap::new();
        for (sym, inst) in &config.symbol_map {
            by_uic.insert((inst.uic, inst.asset_type), sym.clone());
        }
        let http =
            NoRetry::new().map_err(|_| ConnectorError::invalid_config("saxo_http_init_failed"))?;
        Ok(Self {
            mode: config.mode,
            origin,
            base_path,
            auth,
            markets: config.markets,
            asset_types: config.asset_types,
            symbol_map: config.symbol_map,
            by_uic,
            page_size: config.page_size,
            max_pages: config.max_pages,
            http,
        })
    }

    pub(crate) fn token_state(&self) -> Option<SaxoTokenState> {
        self.auth.snapshot()
    }

    pub(crate) async fn force_refresh<C, R>(
        &self,
        clock: &C,
        deadline: Deadline,
        reload: R,
    ) -> Result<SaxoTokenState, ConnectorError>
    where
        C: Clock + ?Sized,
        R: FnMut() -> Option<String>,
    {
        reject_saxo_paper_network(self.mode)?;
        reject_saxo_live_mode(self.mode)?;
        self.auth
            .refresh(&self.http, clock, deadline, reload)
            .await
            .map_err(|e| match e {
                RefreshFailure::Refused => ConnectorError::invalid_config("saxo_refresh_refused"),
                RefreshFailure::Transport => {
                    ConnectorError::invalid_config("saxo_refresh_transport_failed")
                }
            })
    }

    /// Idempotent GET: proactive refresh if expired, at most one refresh+retry on HTTP 401.
    pub(crate) async fn read_json<C: Clock + ?Sized>(
        &self,
        path_and_query: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<Value, String>, ConnectorError> {
        reject_saxo_paper_network(self.mode)?;
        reject_saxo_live_mode(self.mode)?;
        if self.auth.is_expired_locally(clock) {
            drop(
                self.auth
                    .refresh(&self.http, clock, deadline, || None)
                    .await,
            );
        }
        for attempt in 0u8..2u8 {
            let reply = match self
                .send_once(Method::GET, path_and_query, None, deadline)
                .await
            {
                Ok(r) => r,
                Err(reason) => return Ok(Err(reason)),
            };
            if reply.status == 401
                && attempt == 0
                && self
                    .auth
                    .refresh(&self.http, clock, deadline, || None)
                    .await
                    .is_ok()
            {
                continue;
            }
            if is_failed_reply(reply.status, reply.body.as_ref()) {
                return Ok(Err(format!("saxo_read_refused_http_{}", reply.status)));
            }
            return match reply.body {
                Some(val) => Ok(Ok(val)),
                None => Ok(Err("saxo_read_empty_or_non_json".to_owned())),
            };
        }
        Ok(Err("saxo_read_refused".to_owned()))
    }

    /// Bounded OData `$top` pagination supporting same-origin absolute and gateway-relative `__next`.
    pub(crate) async fn read_rows<C: Clock + ?Sized>(
        &self,
        path: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<Vec<Map<String, Value>>, String>, ConnectorError> {
        let sep = if path.contains('?') { '&' } else { '?' };
        let mut next = format!("{path}{sep}$top={}", self.page_size);
        let mut seen = BTreeSet::new();
        seen.insert(next.clone());
        let mut all = Vec::new();
        for _ in 0..self.max_pages {
            let data = match self.read_json(&next, clock, deadline).await? {
                Ok(val) => val,
                Err(reason) => return Ok(Err(reason)),
            };
            let Some(obj) = data.as_object() else {
                return Ok(Err("saxo_list_not_object".to_owned()));
            };
            let Some(page) = obj.get("Data").and_then(Value::as_array) else {
                return Ok(Err("saxo_list_missing_data".to_owned()));
            };
            for item in page {
                let Some(row) = item.as_object() else {
                    return Ok(Err("saxo_list_row_not_object".to_owned()));
                };
                all.push(row.clone());
            }
            match obj.get("__next") {
                None | Some(Value::Null) => return Ok(Ok(all)),
                Some(Value::String(s)) if s.is_empty() => return Ok(Ok(all)),
                Some(Value::String(s)) => {
                    let resolved = match self.resolve_continuation_next(s) {
                        Ok(rel) => rel,
                        Err(reason) => return Ok(Err(reason)),
                    };
                    if !seen.insert(resolved.clone()) {
                        return Ok(Err("saxo_continuation_cycle".to_owned()));
                    }
                    next = resolved;
                }
                Some(_) => return Ok(Err("saxo_continuation_invalid_type".to_owned())),
            }
        }
        Ok(Err("saxo_pagination_budget_exceeded".to_owned()))
    }

    pub(crate) fn resolve_continuation_next(&self, raw: &str) -> Result<String, String> {
        if raw
            .bytes()
            .any(|b| b <= 0x20 || b >= 0x7f || matches!(b, b'#' | b'\\'))
        {
            return Err("saxo_continuation_invalid_chars".to_owned());
        }
        let raw_pq = if raw.starts_with('/') {
            if raw.starts_with("//") {
                return Err("saxo_continuation_protocol_relative".to_owned());
            }
            raw
        } else if let Some((scheme, rest)) = raw.split_once("://") {
            let Some((orig_scheme, orig_auth)) = self.origin.split_once("://") else {
                return Err("saxo_continuation_origin_mismatch".to_owned());
            };
            if !scheme.eq_ignore_ascii_case(orig_scheme) {
                return Err("saxo_continuation_origin_mismatch".to_owned());
            }
            let Some(slash) = rest.find('/') else {
                return Err("saxo_continuation_missing_path".to_owned());
            };
            let auth = rest
                .get(..slash)
                .ok_or_else(|| "saxo_continuation_invalid_authority".to_owned())?;
            let pq = rest
                .get(slash..)
                .ok_or_else(|| "saxo_continuation_missing_path".to_owned())?;
            if auth.contains('@') || auth.contains('?') {
                return Err("saxo_continuation_invalid_authority".to_owned());
            }
            if !auth.eq_ignore_ascii_case(orig_auth) {
                return Err("saxo_continuation_origin_mismatch".to_owned());
            }
            if pq.starts_with("//") {
                return Err("saxo_continuation_invalid_path".to_owned());
            }
            pq
        } else {
            return Err("saxo_continuation_invalid_link".to_owned());
        };
        let path_only = raw_pq.split('?').next().unwrap_or(raw_pq);
        if path_only.split('/').any(|seg| seg == "..") {
            return Err("saxo_continuation_path_traversal".to_owned());
        }
        let subpath = if self.base_path.is_empty() {
            raw_pq
        } else {
            let Some(after) = raw_pq.strip_prefix(self.base_path.as_str()) else {
                return Err("saxo_continuation_gateway_mismatch".to_owned());
            };
            if !after.starts_with('/') || after.starts_with("//") {
                return Err("saxo_continuation_gateway_mismatch".to_owned());
            }
            after
        };
        let target = format!("{}{subpath}", self.base_path);
        if !NoRetry::preserves_target(&self.origin, &target) {
            return Err("saxo_continuation_invalid_target".to_owned());
        }
        Ok(subpath.to_owned())
    }

    /// Single `NoRetry` write (POST/PATCH/DELETE). NEVER re-sent, even on HTTP 401!
    pub(crate) async fn write_json<C: Clock + ?Sized>(
        &self,
        method: Method,
        path_and_query: &str,
        raw_json_body: Option<Vec<u8>>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<SaxoReply, SaxoWriteFailure>, ConnectorError> {
        reject_saxo_paper_network(self.mode)?;
        reject_saxo_live_mode(self.mode)?;
        if self.auth.is_expired_locally(clock)
            && self
                .auth
                .refresh(&self.http, clock, deadline, || None)
                .await
                .is_err()
        {
            return Ok(Err(SaxoWriteFailure::Definitive {
                kind: SaxoRejectKind::Rejected,
                code: "TOKEN_REFRESH_FAILED".to_owned(),
                reason: "token_refresh_failed",
            }));
        }
        let reply = match self
            .send_once(method, path_and_query, raw_json_body, deadline)
            .await
        {
            Ok(r) => r,
            Err(reason) => {
                return Ok(Err(SaxoWriteFailure::Unknown {
                    http_status: 0,
                    observed_order_id: None,
                    reason,
                }));
            }
        };
        if !is_failed_reply(reply.status, reply.body.as_ref()) {
            return Ok(Ok(reply));
        }
        if reply.status == 401 {
            // Refresh for subsequent calls ONLY; this write is NEVER re-sent.
            drop(
                self.auth
                    .refresh(&self.http, clock, deadline, || None)
                    .await,
            );
        }
        Ok(Err(saxo_classify_write_failure(
            reply.status,
            reply.body.as_ref(),
        )))
    }

    async fn send_once(
        &self,
        method: Method,
        path_and_query: &str,
        body: Option<Vec<u8>>,
        deadline: Deadline,
    ) -> Result<SaxoReply, String> {
        let target = format!("{}{path_and_query}", self.base_path);
        if !NoRetry::preserves_target(&self.origin, &target) {
            return Err("saxo_invalid_target".to_owned());
        }
        let mut headers = HeaderMap::new();
        let auth_hdr = self
            .auth
            .bearer_header()
            .map_err(|_| "saxo_invalid_bearer_header".to_owned())?;
        headers.insert(AUTHORIZATION, auth_hdr);
        let payload = match body {
            Some(bytes) => {
                headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                bytes
            }
            None => Vec::new(),
        };
        let url = format!("{}{target}", self.origin);
        let mut resp = self
            .http
            .send(deadline, method, &url, headers, payload)
            .await
            .map_err(|_| "saxo_transport_no_reply".to_owned())?;
        let status = resp.status().as_u16();
        let raw = read_body_bounded(&mut resp, MAX_RESPONSE_BYTES)
            .await
            .map_err(|r| format!("saxo_{r}"))?;
        let parsed = if raw.is_empty() {
            None
        } else {
            // Rule 3: non-JSON body becomes `None` so status decides (no parse crash).
            parse_strict_json(&raw).ok()
        };
        Ok(SaxoReply {
            status,
            body: parsed,
        })
    }

    pub(crate) fn display_symbol(&self, uic: i64, asset: &str) -> String {
        SaxoAssetType::from_wire_str(asset)
            .and_then(|at| self.by_uic.get(&(uic, at)).cloned())
            .unwrap_or_else(|| format!("saxo:{uic}:{asset}"))
    }

    pub(crate) fn market_of(&self, uic: i64, asset: &str) -> Option<SaxoMarket> {
        if let Some(at) = SaxoAssetType::from_wire_str(asset) {
            if let Some(name) = self.by_uic.get(&(uic, at)) {
                if let Some(inst) = self.symbol_map.get(name) {
                    return Some(inst.market);
                }
            }
        }
        if asset == "FxSpot" {
            Some(SaxoMarket::Fx)
        } else {
            None
        }
    }
}
