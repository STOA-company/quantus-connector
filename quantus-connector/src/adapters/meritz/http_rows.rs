//! Meritz read-page helpers: query targets, `data` row extraction, continuation, and page merge.
use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::adapters::meritz::parse::encode_query_string;

pub(crate) fn build_query_target(path: &str, params: &[(&str, String)]) -> String {
    if params.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{}", encode_query_string(params))
    }
}

pub(crate) fn extract_data_rows(
    obj: &Map<String, Value>,
) -> Result<Vec<Map<String, Value>>, String> {
    match obj.get("data") {
        // Only the explicit "no data" code proves an empty list when `data` itself is absent.
        None | Some(Value::Null) if obj.get("rsp_cd").and_then(Value::as_str) == Some("5820") => {
            Ok(Vec::new())
        }
        None | Some(Value::Null) => Err("meritz_list_data_missing".to_owned()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(map) = item.as_object() else {
                    return Err("meritz_list_row_not_object".to_owned());
                };
                out.push(map.clone());
            }
            Ok(out)
        }
        Some(Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Object(_)) => {
            Err("meritz_list_data_not_array".to_owned())
        }
    }
}

pub(crate) fn parse_meritz_continuation(
    obj: &Map<String, Value>,
) -> Result<(bool, Option<String>), String> {
    let raw_cont = obj.get("tr_cont");
    let is_end = match raw_cont {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) if s.is_empty() || s == "0" => true,
        Some(Value::Number(n)) if n.as_u64() == Some(0) => true,
        Some(Value::String(s)) if s == "1" => false,
        Some(Value::Number(n)) if n.as_u64() == Some(1) => false,
        _ => return Err("meritz_invalid_tr_cont".to_owned()),
    };
    let key_opt = match obj.get("tr_cont_key") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::String(_)) => None,
        Some(Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
            return Err("meritz_invalid_tr_cont_key".to_owned());
        }
    };
    if is_end {
        Ok((true, key_opt))
    } else {
        let Some(key) = key_opt else {
            return Err("meritz_missing_tr_cont_key".to_owned());
        };
        Ok((false, Some(key)))
    }
}

pub(crate) fn merge_page_rows(
    pages: Vec<Vec<Map<String, Value>>>,
    dedup_keys: Option<&[&str]>,
) -> Result<Vec<Map<String, Value>>, String> {
    let Some(keys) = dedup_keys else {
        return Ok(pages.into_iter().flatten().collect());
    };
    let mut earlier: BTreeMap<Vec<String>, Vec<Map<String, Value>>> = BTreeMap::new();
    let mut out = Vec::new();
    for page in pages {
        let mut current: BTreeMap<Vec<String>, Vec<Map<String, Value>>> = BTreeMap::new();
        for row in page {
            let identity = keys
                .iter()
                .map(|k| row.get(*k).map_or_else(String::new, Value::to_string))
                .collect::<Vec<_>>();
            if let Some(prev_rows) = earlier.get(&identity) {
                if prev_rows.iter().any(|seen| seen == &row) {
                    continue;
                }
                return Err("meritz_holdings_page_row_conflict".to_owned());
            }
            current.entry(identity).or_default().push(row.clone());
            out.push(row);
        }
        for (identity, rows) in current {
            earlier.entry(identity).or_default().extend(rows);
        }
    }
    Ok(out)
}

/// Only ordinary domestic stock rows can be represented by the KR reader.
/// Reject a mixed or unidentified page before its rows can be filtered out.
pub(super) fn complete_kr_page(obj: &Map<String, Value>, holdings: bool) -> bool {
    let Some(rows) = obj.get("data").and_then(Value::as_array) else {
        return false;
    };
    let continuation = match obj.get("tr_cont").and_then(Value::as_str) {
        Some("0") => !obj.contains_key("tr_cont_key"),
        Some("1") => obj
            .get("tr_cont_key")
            .and_then(Value::as_str)
            .is_some_and(|key| !key.trim().is_empty()),
        _ => false,
    };
    continuation
        && (!holdings
            || rows.iter().all(|row| {
                row.get("pros_trgt_cls_code").and_then(Value::as_str) == Some("1")
                    && row.get("mksc_cls_name").and_then(Value::as_str) == Some("주식일반")
            }))
}

#[test]
fn kr_holdings_requires_explicit_rows_and_page_end() -> Result<(), Box<dyn std::error::Error>> {
    let page = serde_json::json!({
        "data": [{
            "iscd": "A005930",
            "pros_trgt_cls_code": "1",
            "mksc_cls_name": "주식일반",
            "rmnd_qty": 10
        }],
        "tr_cont": "0"
    });
    let sample = page.as_object().ok_or("holdings page")?;
    assert!(complete_kr_page(sample, true));
    for key in ["data", "tr_cont"] {
        let mut missing = sample.clone();
        missing.remove(key);
        assert!(!complete_kr_page(&missing, true));
        missing.insert(key.into(), Value::Null);
        assert!(!complete_kr_page(&missing, true));
    }
    let mut cut = sample.clone();
    cut.insert("tr_cont".into(), Value::String("1".into()));
    assert!(!complete_kr_page(&cut, true));
    let mut malformed = sample.clone();
    malformed
        .get_mut("data")
        .and_then(Value::as_array_mut)
        .and_then(|rows| rows.first_mut())
        .and_then(Value::as_object_mut)
        .ok_or("holding")?
        .remove("mksc_cls_name");
    assert!(!complete_kr_page(&malformed, true));
    Ok(())
}
