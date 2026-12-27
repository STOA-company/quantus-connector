//! Read-only broker-confirmed KB child cancel row extraction (`SSQM2341` / `SPQM2204`) and aggregation.
use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::{
    adapters::kb::{
        env::is_valid_kb_order_no,
        parse::{classify_kb_quantity_status, parse_nonneg_whole, u64_to_qty},
        types::KbOrderRow,
    },
    core::{ConnectorError, Market},
};

pub(crate) struct OrderListQuery {
    pub(crate) tr: &'static str,
    pub(crate) body: Map<String, Value>,
    pub(crate) block_key: &'static str,
    pub(crate) count_key: &'static str,
}

pub(crate) fn build_order_list_query(
    market: Market,
    order_date: &str,
) -> Result<OrderListQuery, ConnectorError> {
    let mut body = Map::new();
    match market {
        Market::Kr => {
            body.insert("ccls_clsf".to_owned(), Value::String("0".to_owned()));
            body.insert("ordr_dt".to_owned(), Value::String(order_date.to_owned()));
            Ok(OrderListQuery {
                tr: "ssqm2341",
                body,
                block_key: "Record1",
                count_key: "grid_cnt1",
            })
        }
        Market::Us => {
            body.insert(
                "strt_ordr_dt".to_owned(),
                Value::String(order_date.to_owned()),
            );
            body.insert(
                "end_ordr_dt".to_owned(),
                Value::String(order_date.to_owned()),
            );
            body.insert("ccls_clsf".to_owned(), Value::String("0".to_owned()));
            body.insert("trd_clsf".to_owned(), Value::String("99".to_owned()));
            body.insert("dl_clsf".to_owned(), Value::String("1".to_owned()));
            Ok(OrderListQuery {
                tr: "spqm2204",
                body,
                block_key: "Record1",
                count_key: "grid_cnt",
            })
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

const CONFIRMED_CANCEL_STATUS: &str = "취소확인";
const CANCEL_SIDE_SUFFIX: &str = "취소";

/// Single broker-confirmed child cancel row linked to a parent order by verbatim `orgn_ordr_no`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KbConfirmedCancel {
    pub(crate) cancel_order_id: String,
    pub(crate) parent_order_id: String,
    pub(crate) symbol: String,
    pub(crate) quantity: u64,
}

pub(crate) type ConfirmedCancelMap = BTreeMap<String, Vec<KbConfirmedCancel>>;

pub(crate) struct AggregatedKbOrders {
    pub(crate) orders: Vec<KbOrderRow>,
    pub(crate) confirmed_cancels: ConfirmedCancelMap,
}

pub(crate) struct ParsedKbOrderEntry {
    pub(crate) row: KbOrderRow,
    pub(crate) quantity_u64: u64,
    pub(crate) filled_u64: u64,
    pub(crate) remaining_u64: u64,
    pub(crate) rejected_marker: bool,
    pub(crate) confirmed_cancel: Option<KbConfirmedCancel>,
}

/// Returns `true` when a KR (`SSQM2341`) row carries an explicit broker rejection marker.
pub(crate) fn has_kr_rejection_marker(row: &Map<String, Value>) -> Result<bool, String> {
    let reason =
        extract_optional_text_strict(row.get("rfsl_rsn_nm"), "kb_ssqm2341_invalid_rfsl_rsn_nm")?;
    let status =
        contains_rejection_keyword(row.get("ordr_st_nm"), "kb_ssqm2341_invalid_ordr_st_nm")?;
    let crct =
        contains_rejection_keyword(row.get("crct_cncl_nm"), "kb_ssqm2341_invalid_crct_cncl_nm")?;
    Ok(reason.is_some() || status || crct)
}

/// Returns `true` when a US (`SPQM2204`) row carries an explicit broker rejection marker.
pub(crate) fn has_us_rejection_marker(row: &Map<String, Value>) -> Result<bool, String> {
    let reason = extract_optional_text_strict(row.get("rfsl_rsn"), "kb_spqm2204_invalid_rfsl_rsn")?;
    let status =
        contains_rejection_keyword(row.get("ordr_st_nm"), "kb_spqm2204_invalid_ordr_st_nm")?;
    Ok(reason.is_some() || status)
}

/// Extracts a broker-confirmed KR (`SSQM2341`) child cancel row.
///
/// Requires verbatim non-zero `orgn_ordr_no != ordr_no`, no rejection marker, zero `crct_q`,
/// zero `tl_ccls_q`/`nccls_q`, and explicit `"취소확인"` status text (never unverified `crct_cncl_ccd`).
pub(crate) fn extract_kr_confirmed_cancel(
    row: &Map<String, Value>,
    order_id: &str,
    symbol: &str,
    quantity: u64,
    filled: u64,
    remaining: u64,
) -> Result<Option<KbConfirmedCancel>, String> {
    let rejected = has_kr_rejection_marker(row)?;
    let ordr_st =
        extract_optional_text_strict(row.get("ordr_st_nm"), "kb_ssqm2341_invalid_ordr_st_nm")?;
    let crct_cncl =
        extract_optional_text_strict(row.get("crct_cncl_nm"), "kb_ssqm2341_invalid_crct_cncl_nm")?;
    let Some(parent_id) = parse_optional_parent_order_no(row, "kb_ssqm2341_invalid_orgn_ordr_no")?
    else {
        return Ok(None);
    };
    if parent_id == order_id || filled != 0 || remaining != 0 || quantity == 0 || rejected {
        return Ok(None);
    }
    if let Some(raw_crct) = row.get("crct_q") {
        let crct_q = parse_nonneg_whole(Some(raw_crct), "kb_ssqm2341_invalid_crct_q")?;
        if crct_q > 0 {
            return Ok(None);
        }
    }
    let status_text = if row.contains_key("ordr_st_nm") {
        ordr_st
    } else {
        crct_cncl
    };
    if status_text != Some(CONFIRMED_CANCEL_STATUS) {
        return Ok(None);
    }
    let cancel_qty = if let Some(raw_cncl) = row.get("cncl_q") {
        let parsed = parse_nonneg_whole(Some(raw_cncl), "kb_ssqm2341_invalid_cncl_q")?;
        if parsed == 0 || parsed > quantity {
            return Ok(None);
        }
        parsed
    } else {
        quantity
    };
    Ok(Some(KbConfirmedCancel {
        cancel_order_id: order_id.to_owned(),
        parent_order_id: parent_id,
        symbol: symbol.to_owned(),
        quantity: cancel_qty,
    }))
}

/// Extracts a broker-confirmed US (`SPQM2204`) child cancel row per official `SPQM2204.json`.
///
/// Requires verbatim non-zero `orgn_ordr_no != ordr_no`, `ordr_st_nm == "취소확인"`,
/// `dl_clsf_nm` ending in `"취소"`, no rejection marker, and `filled == 0 && remaining == 0`.
pub(crate) fn extract_us_confirmed_cancel(
    row: &Map<String, Value>,
    order_id: &str,
    symbol: &str,
    quantity: u64,
    filled: u64,
    remaining: u64,
) -> Result<Option<KbConfirmedCancel>, String> {
    let rejected = has_us_rejection_marker(row)?;
    let status =
        extract_optional_text_strict(row.get("ordr_st_nm"), "kb_spqm2204_invalid_ordr_st_nm")?;
    let dl_clsf =
        extract_optional_text_strict(row.get("dl_clsf_nm"), "kb_spqm2204_invalid_dl_clsf_nm")?;
    let Some(parent_id) = parse_optional_parent_order_no(row, "kb_spqm2204_invalid_orgn_ordr_no")?
    else {
        return Ok(None);
    };
    if parent_id == order_id || filled != 0 || remaining != 0 || quantity == 0 || rejected {
        return Ok(None);
    }
    let status_ok = status == Some(CONFIRMED_CANCEL_STATUS);
    let side_is_cancel = dl_clsf.is_some_and(|s| s.ends_with(CANCEL_SIDE_SUFFIX));
    if !status_ok || !side_is_cancel {
        return Ok(None);
    }
    Ok(Some(KbConfirmedCancel {
        cancel_order_id: order_id.to_owned(),
        parent_order_id: parent_id,
        symbol: symbol.to_owned(),
        quantity,
    }))
}

/// Aggregates confirmed child cancel rows onto parent rows and recomputes exact conservation status.
pub(crate) fn aggregate_confirmed_cancels(
    entries: Vec<ParsedKbOrderEntry>,
    wanted: Option<&str>,
) -> Result<AggregatedKbOrders, String> {
    let mut by_parent: ConfirmedCancelMap = BTreeMap::new();
    let mut parent_symbols: BTreeMap<String, String> = BTreeMap::new();
    for entry in &entries {
        parent_symbols.insert(entry.row.order_id.clone(), entry.row.symbol.clone());
        if let Some(cancel) = &entry.confirmed_cancel {
            by_parent
                .entry(cancel.parent_order_id.clone())
                .or_default()
                .push(cancel.clone());
        }
    }
    for (parent_id, children) in &by_parent {
        if let Some(parent_sym) = parent_symbols.get(parent_id) {
            if children.iter().any(|c| &c.symbol != parent_sym) {
                return Err("kb_cancel_row_symbol_mismatch".to_owned());
            }
        }
    }
    let mut orders = Vec::new();
    for mut entry in entries {
        let confirmed_cancelled = if entry.confirmed_cancel.is_some() {
            entry.quantity_u64
        } else {
            sum_child_cancels(by_parent.get(&entry.row.order_id))?
        };
        entry.row.confirmed_cancelled =
            u64_to_qty(confirmed_cancelled, "kb_order_confirmed_cancelled")?;
        entry.row.status = classify_kb_quantity_status(
            entry.quantity_u64,
            entry.filled_u64,
            confirmed_cancelled,
            entry.remaining_u64,
            entry.rejected_marker,
        )?;
        if wanted.is_none_or(|w| entry.row.symbol == w) {
            orders.push(entry.row);
        }
    }
    Ok(AggregatedKbOrders {
        orders,
        confirmed_cancels: by_parent,
    })
}

fn sum_child_cancels(children: Option<&Vec<KbConfirmedCancel>>) -> Result<u64, String> {
    let mut total: u64 = 0;
    if let Some(list) = children {
        for item in list {
            total = total
                .checked_add(item.quantity)
                .ok_or_else(|| "kb_ledger_quantities_inconsistent".to_owned())?;
        }
    }
    Ok(total)
}

fn parse_optional_parent_order_no(
    row: &Map<String, Value>,
    err_label: &str,
) -> Result<Option<String>, String> {
    let Some(raw_val) = row.get("orgn_ordr_no") else {
        return Ok(None);
    };
    let Some(raw) = raw_val.as_str() else {
        return Err(err_label.to_owned());
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.bytes().all(|b| b == b'0') {
        return Ok(None);
    }
    if !is_valid_kb_order_no(trimmed) {
        return Err(err_label.to_owned());
    }
    Ok(Some(trimmed.to_owned()))
}

fn contains_rejection_keyword(value: Option<&Value>, err: &str) -> Result<bool, String> {
    Ok(extract_optional_text_strict(value, err)?
        .is_some_and(|s| s.contains("거부") || s.contains("거절")))
}

fn extract_optional_text_strict<'a>(
    raw: Option<&'a Value>,
    err: &str,
) -> Result<Option<&'a str>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            if s.chars().any(char::is_control) {
                return Err(err.to_owned());
            }
            let trimmed = s.trim();
            Ok((!trimmed.is_empty()).then_some(trimmed))
        }
        Some(Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
            Err(err.to_owned())
        }
    }
}
