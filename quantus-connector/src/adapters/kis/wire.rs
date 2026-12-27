//! KIS HTTP transport (`NoRetry`), envelope/header parsing, strict decimals, and pure civil dates.
use qb_http_client::{
    header::{HeaderMap, HeaderName, HeaderValue, AUTHORIZATION, CONTENT_TYPE},
    Method, NoRetry, StatusCode,
};
use qb_types::{
    time::{Deadline, UtcInstant},
    Currency, Price,
};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::kis::{
        env::{
            require_allowed_kis_mock_origin, require_allowed_kis_read_origin, validate_account,
            validate_credentials, KIS_FORBIDDEN_ORIGIN_REASON,
        },
        json::{validate_json_object_reject_duplicate_keys, StrictJsonError},
        KisAccount, KisConfig, KisCredentials, KisUsVenue, KIS_MAX_PAGES,
    },
    core::{
        classify_http_error, is_safe_identifier, normalize_origin, parse_strict_decimal,
        read_body_bounded, ConnectorError, MAX_RESPONSE_BYTES,
    },
};

const APPKEY_HEADER: HeaderName = HeaderName::from_static("appkey");
const APPSECRET_HEADER: HeaderName = HeaderName::from_static("appsecret");
const TR_ID_HEADER: HeaderName = HeaderName::from_static("tr_id");
const TR_CONT_HEADER: HeaderName = HeaderName::from_static("tr_cont");
const SAMPLE_ORIGIN_TARGET: &str = "/uapi/domestic-stock/v1/quotations/inquire-price";

pub(crate) struct KisHttpResponse {
    pub(crate) status: StatusCode,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Vec<u8>,
}

pub(crate) struct KisTransport {
    pub(crate) origin: String,
    pub(crate) credentials: KisCredentials,
    pub(crate) account: KisAccount,
    pub(crate) us_venue: Option<KisUsVenue>,
    pub(crate) is_integrated: bool,
    pub(crate) max_pages: usize,
    allow_approved_external_read_hosts: bool,
    http: NoRetry,
}

impl KisTransport {
    /// Strict mock/loopback constructor used by write clients (`KisOrderClient`).
    pub(crate) fn new(config: KisConfig) -> Result<Self, ConnectorError> {
        Self::build(config, false)
    }

    /// Read-only constructor honoring `config.allow_approved_external_read_hosts`.
    pub(crate) fn new_for_read_only(config: KisConfig) -> Result<Self, ConnectorError> {
        let allow_external = config.allow_approved_external_read_hosts;
        Self::build(config, allow_external)
    }

    fn build(
        config: KisConfig,
        allow_approved_external_read_hosts: bool,
    ) -> Result<Self, ConnectorError> {
        let origin = normalize_origin(&config.base_url, SAMPLE_ORIGIN_TARGET)?;
        require_allowed_kis_read_origin(&origin, allow_approved_external_read_hosts)?;
        validate_credentials(&config.credentials)?;
        validate_account(&config.account)?;
        if config.max_pages == 0 || config.max_pages > KIS_MAX_PAGES {
            return Err(ConnectorError::invalid_config("invalid_kis_max_pages"));
        }
        let http = NoRetry::new()
            .map_err(|_| ConnectorError::invalid_config("http_client_init_failed"))?;
        Ok(Self {
            origin,
            credentials: config.credentials,
            account: config.account,
            us_venue: config.us_venue,
            is_integrated: config.is_integrated,
            max_pages: config.max_pages,
            allow_approved_external_read_hosts,
            http,
        })
    }

    pub(crate) fn origin(&self) -> &str {
        &self.origin
    }

    pub(crate) fn allow_approved_external_read_hosts(&self) -> bool {
        self.allow_approved_external_read_hosts
    }

    pub(crate) fn check_token_valid(&self, now: UtcInstant) -> Result<(), String> {
        if let Some(expires_at) = self.credentials.token_expires_at {
            if now.utc() >= expires_at.utc() {
                return Err("kis_token_expired".to_owned());
            }
        }
        Ok(())
    }

    pub(crate) async fn send_get(
        &self,
        target: &str,
        tr_id: &str,
        tr_cont: Option<&str>,
        deadline: Deadline,
    ) -> Result<KisHttpResponse, String> {
        if require_allowed_kis_read_origin(&self.origin, self.allow_approved_external_read_hosts)
            .is_err()
        {
            return Err(KIS_FORBIDDEN_ORIGIN_REASON.to_owned());
        }
        if !NoRetry::preserves_target(&self.origin, target) {
            return Err("kis_invalid_request_target".to_owned());
        }
        let headers = self
            .build_headers(tr_id, tr_cont, false)
            .map_err(|_| "kis_invalid_request_headers".to_owned())?;
        let url = format!("{}{target}", self.origin);
        self.execute(Method::GET, &url, headers, Vec::new(), deadline)
            .await
    }

    pub(crate) async fn send_post(
        &self,
        path: &str,
        tr_id: &str,
        body: Vec<u8>,
        deadline: Deadline,
    ) -> Result<KisHttpResponse, String> {
        if require_allowed_kis_mock_origin(&self.origin).is_err() {
            return Err(KIS_FORBIDDEN_ORIGIN_REASON.to_owned());
        }
        if !NoRetry::preserves_target(&self.origin, path) {
            return Err("kis_invalid_request_target".to_owned());
        }
        let headers = self
            .build_headers(tr_id, None, true)
            .map_err(|_| "kis_invalid_request_headers".to_owned())?;
        let url = format!("{}{path}", self.origin);
        self.execute(Method::POST, &url, headers, body, deadline)
            .await
    }

    async fn execute(
        &self,
        method: Method,
        url: &str,
        headers: HeaderMap,
        body: Vec<u8>,
        deadline: Deadline,
    ) -> Result<KisHttpResponse, String> {
        let mut response = self
            .http
            .send(deadline, method, url, headers, body)
            .await
            .map_err(classify_http_error)?;
        let status = response.status();
        let resp_headers = response.headers().clone();
        let raw_body = read_body_bounded(&mut response, MAX_RESPONSE_BYTES).await?;
        Ok(KisHttpResponse {
            status,
            headers: resp_headers,
            body: raw_body,
        })
    }

    fn build_headers(
        &self,
        tr_id: &str,
        tr_cont: Option<&str>,
        json_content_type: bool,
    ) -> Result<HeaderMap, ConnectorError> {
        let mut headers = HeaderMap::new();
        let bearer = format!("Bearer {}", self.credentials.access_token.expose());
        let auth_val = HeaderValue::from_str(&bearer)
            .map_err(|_| ConnectorError::invalid_config("invalid_kis_access_token"))?;
        let appkey_val = HeaderValue::from_str(self.credentials.app_key.expose())
            .map_err(|_| ConnectorError::invalid_config("invalid_kis_app_key"))?;
        let appsecret_val = HeaderValue::from_str(self.credentials.app_secret.expose())
            .map_err(|_| ConnectorError::invalid_config("invalid_kis_app_secret"))?;
        let tr_id_val = HeaderValue::from_str(tr_id)
            .map_err(|_| ConnectorError::invalid_config("invalid_kis_tr_id"))?;
        headers.insert(AUTHORIZATION, auth_val);
        headers.insert(APPKEY_HEADER, appkey_val);
        headers.insert(APPSECRET_HEADER, appsecret_val);
        headers.insert(TR_ID_HEADER, tr_id_val);
        if let Some(cont) = tr_cont {
            let cont_val = HeaderValue::from_str(cont)
                .map_err(|_| ConnectorError::invalid_config("invalid_kis_tr_cont"))?;
            headers.insert(TR_CONT_HEADER, cont_val);
        }
        if json_content_type {
            headers.insert(
                CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            );
        }
        Ok(headers)
    }
}

pub(crate) fn parse_kis_tr_cont(headers: &HeaderMap) -> Result<bool, String> {
    let mut values = headers.get_all(TR_CONT_HEADER).iter();
    let Some(first) = values.next() else {
        return Ok(false);
    };
    if values.next().is_some() {
        return Err("kis_duplicate_tr_cont".to_owned());
    }
    let text = first
        .to_str()
        .map_err(|_| "kis_invalid_tr_cont".to_owned())?;
    match text.trim() {
        "F" | "M" => Ok(true),
        "" | "D" | "E" => Ok(false),
        _ => Err("kis_invalid_tr_cont".to_owned()),
    }
}

pub(crate) fn parse_kis_envelope(resp: &KisHttpResponse) -> Result<Map<String, Value>, String> {
    if resp.status != StatusCode::OK {
        if let Ok(Value::Object(obj)) = serde_json::from_slice::<Value>(&resp.body) {
            if obj.get("msg_cd").and_then(Value::as_str).map(str::trim) == Some("APBK1350") {
                return Err("kis_transient_APBK1350".to_owned());
            }
        }
        return Err(format!("kis_http_status_{}", resp.status.as_u16()));
    }
    match validate_json_object_reject_duplicate_keys(&resp.body) {
        Ok(()) => {}
        Err(StrictJsonError::DuplicateKey) => return Err("kis_duplicate_json_key".to_owned()),
        Err(StrictJsonError::InvalidJson) => return Err("kis_invalid_json".to_owned()),
        Err(StrictJsonError::NonObject) => return Err("kis_non_object_json".to_owned()),
    }
    let Value::Object(map) =
        serde_json::from_slice::<Value>(&resp.body).map_err(|_| "kis_invalid_json".to_owned())?
    else {
        return Err("kis_non_object_json".to_owned());
    };
    let Some(rt_cd) = map.get("rt_cd").and_then(Value::as_str).map(str::trim) else {
        return Err("kis_missing_rt_cd".to_owned());
    };
    if rt_cd != "0" {
        let msg_cd = map.get("msg_cd").and_then(Value::as_str).map(str::trim);
        if msg_cd == Some("APBK1350") {
            return Err("kis_transient_APBK1350".to_owned());
        }
        let safe_rt = if is_safe_identifier(rt_cd) {
            rt_cd
        } else {
            "invalid"
        };
        if let Some(code) = msg_cd.filter(|c| is_safe_identifier(c)) {
            return Err(format!("kis_rt_cd_{safe_rt}_{code}"));
        }
        return Err(format!("kis_rt_cd_{safe_rt}"));
    }
    Ok(map)
}

pub(crate) fn parse_whole_u64(raw: Option<&Value>, field: &str) -> Result<u64, String> {
    let text = raw
        .and_then(Value::as_str)
        .map(str::trim)
        .ok_or_else(|| format!("kis_missing_or_non_string_{field}"))?;
    let dec = parse_strict_decimal(text).ok_or_else(|| format!("kis_invalid_decimal_{field}"))?;
    if dec < Decimal::ZERO {
        return Err(format!("kis_negative_{field}"));
    }
    if !dec.fract().is_zero() {
        return Err(format!("kis_fractional_{field}"));
    }
    u64::try_from(dec).map_err(|_| format!("kis_overflow_{field}"))
}

pub(crate) fn parse_non_negative_decimal(
    raw: Option<&Value>,
    field: &str,
) -> Result<Decimal, String> {
    let text = raw
        .and_then(Value::as_str)
        .map(str::trim)
        .ok_or_else(|| format!("kis_missing_or_non_string_{field}"))?;
    let dec = parse_strict_decimal(text).ok_or_else(|| format!("kis_invalid_decimal_{field}"))?;
    if dec < Decimal::ZERO {
        return Err(format!("kis_negative_{field}"));
    }
    Ok(dec)
}

pub(crate) fn parse_optional_positive_price(
    raw: Option<&Value>,
    currency: &Currency,
    field: &str,
) -> Result<Option<Price>, String> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let text = val
        .as_str()
        .map(str::trim)
        .ok_or_else(|| format!("kis_non_string_{field}"))?;
    if text.is_empty() {
        return Ok(None);
    }
    let dec = parse_strict_decimal(text).ok_or_else(|| format!("kis_invalid_price_{field}"))?;
    if dec < Decimal::ZERO {
        return Err(format!("kis_negative_price_{field}"));
    }
    if dec.is_zero() {
        return Ok(None);
    }
    let price = Price::parse(&dec.normalize().to_string(), currency.clone())
        .map_err(|_| format!("kis_invalid_price_{field}"))?;
    Ok(Some(price))
}

pub(crate) fn percent_encode_query_value(raw: &str) -> String {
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

pub(crate) fn encode_cursor_pair(first: &str, second: &str) -> Option<String> {
    if first.is_empty() && second.is_empty() {
        return None;
    }
    serde_json::to_string(&(first, second)).ok()
}

pub(crate) fn decode_cursor_pair(cursor: &str) -> Option<(String, String)> {
    serde_json::from_str::<(String, String)>(cursor).ok()
}

pub(crate) use crate::adapters::kis::dates::{
    kst_today_yyyymmdd, us_eastern_ledger_window, validate_yyyymmdd,
};
pub(crate) use crate::adapters::kis::env::{
    is_valid_kr_symbol, is_valid_us_symbol, validate_mock_scope,
};
