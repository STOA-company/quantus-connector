//! Strict LS Securities header & CTS continuation pagination bounded by `LS_MAX_PAGES`.
use std::collections::BTreeSet;
use std::sync::Mutex;

use qb_http_client::header::{HeaderMap, HeaderName};
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use serde_json::{Map, Value};

use crate::{
    adapters::ls::http::{LsTransport, TR_CONT_HEADER, TR_CONT_KEY_HEADER},
    page::{collect_pages, CollectedPages, Page},
};

/// Continuation specification for KR body-CTS + header paginated TRs (`t0424`, `t0425`).
pub(crate) struct LsCtsPageSpec<'a> {
    pub(crate) path: &'a str,
    pub(crate) tr_cd: &'a str,
    pub(crate) in_block_key: &'a str,
    pub(crate) out_block_key: &'a str,
    pub(crate) cursor_field: &'a str,
    pub(crate) base_in_block: Map<String, Value>,
}

/// Header-only paginated read (`COSOQ00201` holdings, `COSAQ00102` orders) bounded by `max_pages`.
pub(crate) async fn collect_header_paginated<C: Clock + ?Sized>(
    transport: &LsTransport,
    path: &str,
    tr_cd: &str,
    body: &Value,
    clock: &C,
    deadline: Deadline,
) -> Observed<CollectedPages<Map<String, Value>>> {
    collect_pages(transport.max_pages, |cursor| async move {
        let (obj, headers) = match transport
            .post_read_object(path, tr_cd, body, cursor.as_deref(), deadline)
            .await
        {
            Ok(pair) => pair,
            Err(reason) => return Observed::Unknown { reason },
        };
        let (end, next_cursor) = match parse_tr_cont_headers(&headers) {
            Ok(pair) => pair,
            Err(reason) => return Observed::Unknown { reason },
        };
        let Ok(observed_at) = clock.now() else {
            return Observed::Unknown {
                reason: "ls_clock_failure".to_owned(),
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

/// Domestic CTS + header paginated read (`t0424`, `t0425`), enforcing strict consistency between
/// `tr_cont`/`tr_cont_key` headers and `<TR>OutBlock.<cts>` body cursor, plus `tr_cont_key` cycles.
pub(crate) async fn collect_cts_paginated<C: Clock + ?Sized>(
    transport: &LsTransport,
    spec: &LsCtsPageSpec<'_>,
    clock: &C,
    deadline: Deadline,
) -> Observed<CollectedPages<Map<String, Value>>> {
    let seen_keys = Mutex::new(BTreeSet::new());
    collect_pages(transport.max_pages, |cursor| {
        let seen_ref = &seen_keys;
        async move {
            let (tr_key, cts_val) = match cursor.as_deref() {
                None => (None, String::new()),
                Some(encoded) => match decode_cts_cursor(encoded) {
                    Some((k, c)) => (Some(k), c),
                    None => {
                        return Observed::Unknown {
                            reason: "ls_invalid_cts_cursor_state".to_owned(),
                        };
                    }
                },
            };
            let mut in_block = spec.base_in_block.clone();
            in_block.insert(spec.cursor_field.to_owned(), Value::String(cts_val));
            let mut root = Map::new();
            root.insert(spec.in_block_key.to_owned(), Value::Object(in_block));
            let body = Value::Object(root);
            let (obj, headers) = match transport
                .post_read_object(spec.path, spec.tr_cd, &body, tr_key.as_deref(), deadline)
                .await
            {
                Ok(pair) => pair,
                Err(reason) => return Observed::Unknown { reason },
            };
            let (end, next_key) = match parse_tr_cont_headers(&headers) {
                Ok(pair) => pair,
                Err(reason) => return Observed::Unknown { reason },
            };
            let body_cts = match extract_body_cts(&obj, spec.out_block_key, spec.cursor_field) {
                Ok(val) => val,
                Err(reason) => return Observed::Unknown { reason },
            };
            let next_cursor = match (end, next_key, !body_cts.trim().is_empty()) {
                (true, None, false) => None,
                (false, Some(key), true) => {
                    let inserted = seen_ref
                        .lock()
                        .map(|mut guard| guard.insert(key.clone()))
                        .unwrap_or(false);
                    if !inserted {
                        return Observed::Unknown {
                            reason: "ls_repeated_tr_cont_key".to_owned(),
                        };
                    }
                    Some(encode_cts_cursor(&key, &body_cts))
                }
                _ => {
                    return Observed::Unknown {
                        reason: "ls_inconsistent_cts_continuation".to_owned(),
                    };
                }
            };
            let Ok(observed_at) = clock.now() else {
                return Observed::Unknown {
                    reason: "ls_clock_failure".to_owned(),
                };
            };
            Observed::Known(Page {
                items: vec![obj],
                end,
                next_cursor,
                observed_at,
            })
        }
    })
    .await
}

pub(crate) fn parse_tr_cont_headers(headers: &HeaderMap) -> Result<(bool, Option<String>), String> {
    let flag = single_header_str(headers, &TR_CONT_HEADER, "tr_cont")?
        .ok_or_else(|| "ls_missing_tr_cont".to_owned())?;
    let key = single_header_str(headers, &TR_CONT_KEY_HEADER, "tr_cont_key")?
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match flag.trim() {
        "N" => match key {
            None => Ok((true, None)),
            Some(_) => Err("ls_contradictory_tr_cont_key_on_end".to_owned()),
        },
        "Y" => {
            let next = key.ok_or_else(|| "ls_incomplete_page_missing_tr_cont_key".to_owned())?;
            Ok((false, Some(next.to_owned())))
        }
        _ => Err("ls_invalid_tr_cont".to_owned()),
    }
}

pub(crate) fn single_header_str<'a>(
    headers: &'a HeaderMap,
    name: &HeaderName,
    label: &str,
) -> Result<Option<&'a str>, String> {
    let mut values = headers.get_all(name).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(format!("ls_duplicate_{label}_header"));
    }
    first
        .to_str()
        .map(Some)
        .map_err(|_| format!("ls_invalid_{label}_header"))
}

fn extract_body_cts(
    obj: &Map<String, Value>,
    out_block_key: &str,
    cursor_field: &str,
) -> Result<String, String> {
    let block = obj
        .get(out_block_key)
        .and_then(Value::as_object)
        .ok_or_else(|| format!("ls_missing_{out_block_key}"))?;
    let val = block
        .get(cursor_field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("ls_missing_{cursor_field}"))?;
    Ok(val.to_owned())
}

fn encode_cts_cursor(tr_cont_key: &str, cts_value: &str) -> String {
    format!("{}:{tr_cont_key}|{cts_value}", tr_cont_key.len())
}

fn decode_cts_cursor(encoded: &str) -> Option<(String, String)> {
    let (len_str, rest) = encoded.split_once(':')?;
    let key_len = len_str.parse::<usize>().ok()?;
    let key = rest.get(..key_len)?;
    let tail = rest.get(key_len..)?;
    let cts = tail.strip_prefix('|')?;
    Some((key.to_owned(), cts.to_owned()))
}
