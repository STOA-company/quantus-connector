//! DBFI KR (`CSPAQ04800`) and US (`CAZCQ00100`) transaction-history and open-order row parsers.
use std::collections::{BTreeMap, BTreeSet};

use qb_types::{Currency, Price};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::dbfi::{
        read_parse::{
            decimal_to_price, first_non_empty, is_valid_us_symbol, normalize_kr_symbol,
            parse_non_negative_decimal, parse_optional_parent_order_no,
            parse_positive_order_no_val, parse_whole_u64, u64_to_qty,
        },
        types::{DbfiOrderLifecycleStatus, DbfiOrderRow},
    },
    core::Market,
    order::OrderSide,
};

pub(crate) fn parse_code_token(raw: Option<&Value>) -> Option<String> {
    match raw {
        Some(Value::Number(n)) => n.as_u64().map(|v| v.to_string()),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            if trimmed.bytes().all(|b| b.is_ascii_digit()) {
                trimmed.parse::<u64>().ok().map(|v| v.to_string())
            } else {
                Some(trimmed.to_owned())
            }
        }
        Some(Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_)) | None => None,
    }
}

pub(crate) fn is_kr_cancel_child(row: &Map<String, Value>) -> Result<bool, String> {
    let Some(ord_no) = parse_positive_order_no_val(row.get("OrdNo")) else {
        return Err("dbfi_kr_row_invalid_ord_no".to_owned());
    };
    let parent = parse_optional_parent_order_no(row.get("OrgOrdNo"))?;
    let Some(parent_no) = parent.filter(|&p| p != ord_no) else {
        return Ok(false);
    };
    let _ = parent_no;
    let code = parse_code_token(row.get("OrdTrxPtnCode"));
    Ok(matches!(code.as_deref(), Some("8" | "9")))
}

/// Parses KR `CSPAQ04800` rows, folding linked cancel rows (`OrdTrxPtnCode` 8/9) into originals.
pub(crate) fn parse_kr_order_rows(
    rows: &[&Map<String, Value>],
    symbol_filter: Option<&str>,
    open_only: bool,
    krw: &Currency,
) -> Result<Vec<DbfiOrderRow>, String> {
    let rows = without_repeats(rows);
    let mut seen = BTreeSet::new();
    let mut children_by_parent: BTreeMap<u64, Vec<&Map<String, Value>>> = BTreeMap::new();
    for &row in &rows {
        let ord_no = parse_positive_order_no_val(row.get("OrdNo"))
            .ok_or_else(|| "dbfi_kr_row_invalid_ord_no".to_owned())?;
        // The KR query takes no date range, and reconcile also requires one row per order number.
        if !seen.insert(ord_no) {
            return Err("dbfi_kr_row_duplicate_ord_no".to_owned());
        }
        if let Some(parent_no) =
            parse_optional_parent_order_no(row.get("OrgOrdNo"))?.filter(|&p| p != ord_no)
        {
            children_by_parent.entry(parent_no).or_default().push(row);
        }
    }
    let mut out = Vec::new();
    for &row in &rows {
        if is_kr_cancel_child(row)? {
            continue;
        }
        let parsed = parse_single_kr_row(row, &children_by_parent, krw)?;
        if symbol_filter.is_some_and(|want| parsed.symbol != want) {
            continue;
        }
        if open_only && parsed.remaining.value() == "0" && !is_kr_cancel_in_flight(row) {
            continue;
        }
        out.push(parsed);
    }
    Ok(out)
}

/// Codes 6/7/9: a cancel was sent but not confirmed, so the order may still be live at the broker.
pub(crate) fn is_kr_cancel_in_flight(row: &Map<String, Value>) -> bool {
    matches!(
        parse_code_token(row.get("OrdTrxPtnCode")).as_deref(),
        Some("6" | "7" | "9")
    )
}

/// Drops exact repeats of a row, such as one row returned on two pages.
fn without_repeats<'a>(rows: &[&'a Map<String, Value>]) -> Vec<&'a Map<String, Value>> {
    let mut out: Vec<&Map<String, Value>> = Vec::with_capacity(rows.len());
    for &row in rows {
        if !out.contains(&row) {
            out.push(row);
        }
    }
    out
}

fn parse_single_kr_row(
    row: &Map<String, Value>,
    children_by_parent: &BTreeMap<u64, Vec<&Map<String, Value>>>,
    krw: &Currency,
) -> Result<DbfiOrderRow, String> {
    let ord_no = parse_positive_order_no_val(row.get("OrdNo"))
        .ok_or_else(|| "dbfi_kr_row_invalid_ord_no".to_owned())?;
    let org_ord = parse_optional_parent_order_no(row.get("OrgOrdNo"))?;
    let raw_sym = row
        .get("IsuNo")
        .and_then(Value::as_str)
        .ok_or_else(|| "dbfi_kr_row_missing_isu_no".to_owned())?;
    let symbol =
        normalize_kr_symbol(raw_sym).ok_or_else(|| "dbfi_kr_row_invalid_isu_no".to_owned())?;
    let filled = parse_whole_u64(row.get("AllExecQty"), "AllExecQty")?;
    let remaining = parse_whole_u64(row.get("MrcAbleQty"), "MrcAbleQty")?;
    let qty_opt = match first_non_empty(row, &["OrdQty"]) {
        Some(v) => Some(parse_whole_u64(Some(v), "OrdQty")?),
        None => None,
    };
    if let Some(qty) = qty_opt {
        if filled > qty || remaining > qty.saturating_sub(filled) {
            return Err("dbfi_kr_execution_qty_exceeds_order".to_owned());
        }
    }
    let kids = children_by_parent
        .get(&ord_no)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let (status, cancelled) = classify_kr_row_status(row, kids, qty_opt, filled, remaining)?;
    let fill_price = parse_kr_fill_price(row, filled, krw)?;
    Ok(DbfiOrderRow {
        order_id: ord_no.to_string(),
        original_order_id: org_ord.map(|n| n.to_string()),
        symbol,
        market: Market::Kr,
        side: parse_side_code(row.get("BnsTpCode")),
        quantity: match qty_opt {
            Some(q) => Some(u64_to_qty(q, "OrdQty")?),
            None => None,
        },
        filled: u64_to_qty(filled, "AllExecQty")?,
        cancelled: u64_to_qty(cancelled, "MrcQty")?,
        remaining: u64_to_qty(remaining, "MrcAbleQty")?,
        fill_price,
        status,
    })
}

fn classify_kr_row_status(
    row: &Map<String, Value>,
    children: &[&Map<String, Value>],
    qty_opt: Option<u64>,
    filled: u64,
    remaining: u64,
) -> Result<(DbfiOrderLifecycleStatus, u64), String> {
    if let Some(qty) = qty_opt {
        if filled > 0 && filled == qty && remaining == 0 {
            return Ok((DbfiOrderLifecycleStatus::Filled, 0));
        }
        if remaining == 0 && filled < qty {
            if let Some(cancelled) = verify_kr_rest_cancelled(row, children, qty, filled)? {
                return Ok((DbfiOrderLifecycleStatus::Cancelled, cancelled));
            }
            return Ok((DbfiOrderLifecycleStatus::Unknown, 0));
        }
    }
    if remaining > 0 {
        let status = if filled > 0 {
            DbfiOrderLifecycleStatus::Partial
        } else {
            DbfiOrderLifecycleStatus::Open
        };
        return Ok((status, 0));
    }
    Ok((DbfiOrderLifecycleStatus::Unknown, 0))
}

/// Exact Rust translation of the reference `_kr_rest_cancelled`: proves unfilled rest was cancelled.
pub(crate) fn verify_kr_rest_cancelled(
    row: &Map<String, Value>,
    children: &[&Map<String, Value>],
    quantity: u64,
    filled: u64,
) -> Result<Option<u64>, String> {
    let rest = quantity.saturating_sub(filled);
    if rest == 0 {
        return Ok(None);
    }
    let own = parse_code_token(row.get("OrdTrxPtnCode"));
    if matches!(own.as_deref(), Some("6" | "7" | "9")) {
        return Ok(None);
    }
    for kid in children {
        let kid_code = parse_code_token(kid.get("OrdTrxPtnCode"));
        if kid_code.as_deref() != Some("8") {
            return Ok(None);
        }
    }
    if own.as_deref() != Some("8") && children.is_empty() {
        return Ok(None);
    }
    let mut reported = Vec::new();
    if let Some(mrc) = first_non_empty(row, &["MrcQty"]) {
        let q = parse_whole_u64(Some(mrc), "MrcQty")?;
        if q > 0 {
            reported.push(q);
        }
    }
    if !children.is_empty() {
        let mut kid_sum = 0_u64;
        for kid in children {
            let Some(kid_qty_val) = first_non_empty(kid, &["OrdQty"]) else {
                return Ok(None);
            };
            let q = parse_whole_u64(Some(kid_qty_val), "OrdQty")?;
            kid_sum = kid_sum
                .checked_add(q)
                .ok_or_else(|| "dbfi_kr_cancel_qty_overflow".to_owned())?;
        }
        reported.push(kid_sum);
    }
    if !reported.is_empty() && reported.iter().all(|&q| q == rest) {
        Ok(Some(rest))
    } else {
        Ok(None)
    }
}

/// Parses US `CAZCQ00100` rows, verifying `USD` currency on fills and quantity bounds.
pub(crate) fn parse_us_order_rows(
    rows: &[&Map<String, Value>],
    symbol_filter: Option<&str>,
    open_only: bool,
    usd: &Currency,
) -> Result<Vec<DbfiOrderRow>, String> {
    let mut out = Vec::new();
    // The US query can span several days, so only exact repeats are proven duplicates.
    for row in without_repeats(rows) {
        let parsed = parse_single_us_row(row, usd)?;
        if symbol_filter.is_some_and(|want| parsed.symbol != want) {
            continue;
        }
        if open_only && parsed.remaining.value() == "0" {
            continue;
        }
        out.push(parsed);
    }
    Ok(out)
}

fn parse_single_us_row(row: &Map<String, Value>, usd: &Currency) -> Result<DbfiOrderRow, String> {
    let ord_no = parse_positive_order_no_val(row.get("OrdNo"))
        .ok_or_else(|| "dbfi_us_row_invalid_ord_no".to_owned())?;
    let org_ord = parse_optional_parent_order_no(row.get("OrgOrdNo"))?;
    let raw_sym = first_non_empty(row, &["SymCode", "AstkIsuNo"])
        .and_then(Value::as_str)
        .ok_or_else(|| "dbfi_us_row_missing_symbol".to_owned())?;
    if !is_valid_us_symbol(raw_sym) {
        return Err("dbfi_us_row_invalid_symbol".to_owned());
    }
    if let Some(ccy) = row.get("CrcyCode").and_then(Value::as_str) {
        if ccy != "USD" {
            return Err("dbfi_us_execution_currency_not_usd".to_owned());
        }
    }
    let filled = parse_whole_u64(row.get("AstkExecQty"), "AstkExecQty")?;
    let remaining = parse_whole_u64(row.get("AstkOrdRmqty"), "AstkOrdRmqty")?;
    let qty_opt = match first_non_empty(row, &["AstkOrdQty"]) {
        Some(v) => Some(parse_whole_u64(Some(v), "AstkOrdQty")?),
        None => None,
    };
    if let Some(qty) = qty_opt {
        if filled > qty || remaining > qty.saturating_sub(filled) {
            return Err("dbfi_us_execution_qty_exceeds_order".to_owned());
        }
    }
    let fill_price = parse_us_fill_price(row, filled, usd)?;
    let status = if qty_opt.is_some_and(|q| filled > 0 && filled == q && remaining == 0) {
        DbfiOrderLifecycleStatus::Filled
    } else if filled > 0 && remaining > 0 {
        DbfiOrderLifecycleStatus::Partial
    } else if remaining > 0 {
        DbfiOrderLifecycleStatus::Open
    } else {
        DbfiOrderLifecycleStatus::Unknown
    };
    Ok(DbfiOrderRow {
        order_id: ord_no.to_string(),
        original_order_id: org_ord.map(|n| n.to_string()),
        symbol: raw_sym.to_owned(),
        market: Market::Us,
        side: parse_side_code(row.get("AstkBnsTpCode")),
        quantity: match qty_opt {
            Some(q) => Some(u64_to_qty(q, "AstkOrdQty")?),
            None => None,
        },
        filled: u64_to_qty(filled, "AstkExecQty")?,
        cancelled: u64_to_qty(0, "cancelled")?,
        remaining: u64_to_qty(remaining, "AstkOrdRmqty")?,
        fill_price,
        status,
    })
}

fn parse_kr_fill_price(
    row: &Map<String, Value>,
    filled: u64,
    krw: &Currency,
) -> Result<Option<Price>, String> {
    if filled == 0 {
        return Ok(None);
    }
    let Some(val) = first_non_empty(row, &["AvrExecPrc"]) else {
        return Ok(None);
    };
    let dec = parse_non_negative_decimal(Some(val), "AvrExecPrc")?;
    if dec <= Decimal::ZERO {
        return Ok(None);
    }
    decimal_to_price(dec, krw, "AvrExecPrc").map(Some)
}

fn parse_us_fill_price(
    row: &Map<String, Value>,
    filled: u64,
    usd: &Currency,
) -> Result<Option<Price>, String> {
    if filled == 0 {
        return Ok(None);
    }
    let Some(val) = first_non_empty(row, &["AstkExecAmt"]) else {
        return Ok(None);
    };
    if row.get("CrcyCode").and_then(Value::as_str) != Some("USD") {
        return Err("dbfi_us_execution_currency_not_usd".to_owned());
    }
    let amt = parse_non_negative_decimal(Some(val), "AstkExecAmt")?;
    if amt <= Decimal::ZERO {
        return Ok(None);
    }
    let avg = amt
        .checked_div(Decimal::from(filled))
        .ok_or_else(|| "dbfi_us_avg_price_div_error".to_owned())?;
    decimal_to_price(avg, usd, "AstkExecAmt").map(Some)
}

pub(crate) fn parse_side_code(raw: Option<&Value>) -> Option<OrderSide> {
    match parse_code_token(raw).as_deref() {
        Some("1") => Some(OrderSide::Sell),
        Some("2") => Some(OrderSide::Buy),
        _ => None,
    }
}
