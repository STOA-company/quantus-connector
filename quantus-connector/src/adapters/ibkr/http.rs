//! Low-level read-only `NoRetry` GET helper and snapshot merge utilities for IBKR options.
use std::collections::BTreeMap;

use qb_http_client::{header::HeaderMap, Method, NoRetry};
use qb_types::time::{Clock, Deadline};
use serde_json::{Map, Value};

use crate::{
    adapters::{
        digitalx::{
            auth::encode_form_params,
            json::{parse_strict_json, StrictJsonError},
        },
        ibkr::{
            env::reject_ibkr_live_mode,
            parse::parse_i64_value,
            types::{
                resolve_field_number, IbkrCalendarDate, IbkrOptionError, IBKR_FIELD_AVAILABILITY,
            },
        },
    },
    core::{classify_http_error, read_body_bounded, ConnectorError, Mode, MAX_RESPONSE_BYTES},
};

pub(crate) struct IbkrEndpoint<'a> {
    pub(crate) http: &'a NoRetry,
    pub(crate) origin: &'a str,
    pub(crate) base_path: &'a str,
    pub(crate) headers: &'a HeaderMap,
}

pub(crate) async fn ibkr_get_json(
    ep: &IbkrEndpoint<'_>,
    mode: Mode,
    path: &str,
    params: &[(&str, &str)],
    deadline: Deadline,
) -> Result<Value, IbkrOptionError> {
    let (http, origin, base_path, headers) = (ep.http, ep.origin, ep.base_path, ep.headers);
    reject_ibkr_live_mode(mode).map_err(IbkrOptionError::Connector)?;
    let query = encode_form_params(params);
    let full_path = format!("{base_path}{path}");
    let target = if query.is_empty() {
        full_path
    } else {
        format!("{full_path}?{query}")
    };
    if !NoRetry::preserves_target(origin, &target) {
        return Err(IbkrOptionError::Connector(ConnectorError::invalid_config(
            "ibkr_invalid_target",
        )));
    }
    let url = format!("{origin}{target}");
    let mut resp = http
        .send(deadline, Method::GET, &url, headers.clone(), Vec::new())
        .await
        .map_err(|e| IbkrOptionError::Transport {
            reason: classify_http_error(e),
        })?;
    let status = resp.status();
    let code = status.as_u16();
    if code == 401 {
        return Err(IbkrOptionError::NotAuthenticated);
    }
    if status.is_server_error() {
        return Err(IbkrOptionError::Transport {
            reason: format!("ibkr_http_{code}"),
        });
    }
    let raw = read_body_bounded(&mut resp, MAX_RESPONSE_BYTES)
        .await
        .map_err(|reason| IbkrOptionError::Transport { reason })?;
    let parsed = parse_strict_json(&raw).map_err(|e| IbkrOptionError::InvalidResponse {
        reason: match e {
            StrictJsonError::DuplicateKey => "IB response contains duplicate JSON keys",
            StrictJsonError::InvalidJson => "IB response is not JSON",
        }
        .to_owned(),
    })?;
    if code >= 400 {
        let detail = parsed
            .as_object()
            .and_then(|o| o.get("error"))
            .and_then(Value::as_str)
            .map(|s| sanitize_detail(s, 160))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "no detail".to_owned());
        return Err(IbkrOptionError::RequestError {
            status: code,
            detail,
        });
    }
    Ok(parsed)
}

pub(crate) fn today_from_clock<C: Clock + ?Sized>(
    clock: &C,
) -> Result<IbkrCalendarDate, IbkrOptionError> {
    let instant = clock
        .now()
        .map_err(|_| IbkrOptionError::Connector(ConnectorError::ClockFailure))?;
    Ok(IbkrCalendarDate::from_utc_instant(instant))
}

pub(crate) fn refuse_past_month(
    month: &str,
    today: IbkrCalendarDate,
) -> Result<(), IbkrOptionError> {
    if let Some(first) = IbkrCalendarDate::parse_mmm_yy(month) {
        if (first.year, first.month) < (today.year, today.month) {
            return Err(IbkrOptionError::ExpiredContract {
                reason: format!("month {month} is already past"),
            });
        }
    }
    Ok(())
}

pub(crate) fn dedup_i64(values: &[i64]) -> Vec<i64> {
    let mut out = Vec::with_capacity(values.len());
    for v in values {
        if !out.contains(v) {
            out.push(*v);
        }
    }
    out
}

pub(crate) fn dedup_field_nums(fields: &[&str]) -> Vec<String> {
    let mut out = Vec::with_capacity(fields.len());
    for f in fields {
        let num = resolve_field_number(f);
        if !out.iter().any(|existing| existing == num) {
            out.push(num.to_owned());
        }
    }
    out
}

pub(crate) fn build_ask_fields(nums: &[String]) -> String {
    let mut parts: Vec<&str> = nums.iter().map(String::as_str).collect();
    if !parts.contains(&IBKR_FIELD_AVAILABILITY) {
        parts.push(IBKR_FIELD_AVAILABILITY);
    }
    parts.join(",")
}

pub(crate) fn join_i64(ids: &[i64]) -> String {
    ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
}

pub(crate) fn merge_snapshot_rows(
    body: &Value,
    merged: &mut BTreeMap<i64, Map<String, Value>>,
) -> Result<(), IbkrOptionError> {
    let arr = body
        .as_array()
        .ok_or_else(|| IbkrOptionError::InvalidResponse {
            reason: "marketdata/snapshot: expected a list".to_owned(),
        })?;
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(cid) = parse_i64_value(obj.get("conid")) else {
            continue;
        };
        let entry = merged.entry(cid).or_default();
        for (k, v) in obj {
            entry.insert(k.clone(), v.clone());
        }
    }
    Ok(())
}

pub(crate) fn has_any_requested_field(row: Option<&Map<String, Value>>, nums: &[String]) -> bool {
    let Some(map) = row else {
        return false;
    };
    nums.iter()
        .any(|k| k != IBKR_FIELD_AVAILABILITY && map.contains_key(k.as_str()))
}

fn sanitize_detail(raw: &str, max_len: usize) -> String {
    raw.chars()
        .filter(|ch| !ch.is_control())
        .take(max_len)
        .collect::<String>()
        .trim()
        .to_owned()
}
