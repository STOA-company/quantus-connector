//! Pure DBFI KR (`CSPAQ04800`) and US (`CAZCQ00100`) reconciliation row matching and cancel folding.
use std::collections::BTreeSet;

use serde_json::{Map, Value};

use crate::{
    adapters::dbfi::{
        read_parse::{
            first_non_empty, is_valid_us_symbol, normalize_kr_symbol,
            parse_optional_parent_order_no, parse_positive_order_no_val, parse_whole_u64,
        },
        read_parse_orders::{
            is_kr_cancel_child, is_kr_cancel_in_flight, parse_code_token, parse_side_code,
            verify_kr_rest_cancelled,
        },
    },
    core::Market,
    order::OrderSide,
};

pub(crate) struct EvaluatedDbfiReconcile {
    pub(crate) order_id: String,
    pub(crate) symbol: String,
    pub(crate) side: Option<OrderSide>,
    pub(crate) accepted_qty: u64,
    pub(crate) filled: u64,
    pub(crate) cancelled: u64,
    pub(crate) remaining: u64,
    pub(crate) confirmed_cancels: Vec<(String, u64)>,
}

/// Evaluates raw KR or US DBFI transaction-history rows for a single `(order_no, symbol)`.
pub(crate) fn evaluate_reconcile_rows(
    market: Market,
    account_ref: &str,
    target_order_no: u64,
    expected_symbol: &str,
    rows: &[&Map<String, Value>],
) -> Result<EvaluatedDbfiReconcile, String> {
    match market {
        Market::Kr => evaluate_kr_rows(account_ref, target_order_no, expected_symbol, rows),
        Market::Us => evaluate_us_rows(account_ref, target_order_no, expected_symbol, rows),
        Market::Crypto => Err("unsupported_market".to_owned()),
    }
}

fn evaluate_kr_rows(
    account_ref: &str,
    target_order_no: u64,
    expected_symbol: &str,
    rows: &[&Map<String, Value>],
) -> Result<EvaluatedDbfiReconcile, String> {
    let mut primaries = Vec::new();
    let mut children = Vec::new();
    for &row in rows {
        let ord_no = parse_positive_order_no_val(row.get("OrdNo"))
            .ok_or_else(|| "dbfi_reconcile_invalid_ord_no".to_owned())?;
        let parent = parse_optional_parent_order_no(row.get("OrgOrdNo"))?;
        if ord_no == target_order_no && !is_kr_cancel_child(row)? {
            primaries.push(row);
        } else if parent == Some(target_order_no) && ord_no != target_order_no {
            children.push(row);
        }
    }
    let [primary] = primaries.as_slice() else {
        return Err("dbfi_reconcile_order_not_uniquely_found".to_owned());
    };
    verify_optional_account(primary, account_ref)?;
    let raw_sym = primary
        .get("IsuNo")
        .and_then(Value::as_str)
        .ok_or_else(|| "dbfi_reconcile_missing_symbol".to_owned())?;
    let symbol =
        normalize_kr_symbol(raw_sym).ok_or_else(|| "dbfi_reconcile_invalid_symbol".to_owned())?;
    if symbol != expected_symbol {
        return Err("dbfi_reconcile_symbol_mismatch".to_owned());
    }
    let accepted_qty = parse_whole_u64(primary.get("OrdQty"), "OrdQty")?;
    let filled = parse_whole_u64(primary.get("AllExecQty"), "AllExecQty")?;
    let remaining = parse_whole_u64(primary.get("MrcAbleQty"), "MrcAbleQty")?;
    if accepted_qty == 0 {
        return Err("dbfi_reconcile_non_positive_accepted_qty".to_owned());
    }
    let (cancelled, confirmed_cancels) = collect_kr_cancel_evidence(
        primary,
        &children,
        account_ref,
        expected_symbol,
        accepted_qty,
        filled,
        remaining,
    )?;
    Ok(EvaluatedDbfiReconcile {
        order_id: target_order_no.to_string(),
        symbol,
        side: parse_side_code(primary.get("BnsTpCode")),
        accepted_qty,
        filled,
        cancelled,
        remaining,
        confirmed_cancels,
    })
}

fn collect_kr_cancel_evidence(
    primary: &Map<String, Value>,
    children: &[&Map<String, Value>],
    account_ref: &str,
    expected_symbol: &str,
    accepted_qty: u64,
    filled: u64,
    remaining: u64,
) -> Result<(u64, Vec<(String, u64)>), String> {
    let own_code = parse_code_token(primary.get("OrdTrxPtnCode"));
    if is_kr_cancel_in_flight(primary) {
        return Err("dbfi_reconcile_order_cancel_in_flight".to_owned());
    }
    let mut seen_kids = BTreeSet::new();
    let mut kid_cancels = Vec::new();
    for kid in children {
        verify_optional_account(kid, account_ref)?;
        let kid_sym = kid
            .get("IsuNo")
            .and_then(Value::as_str)
            .and_then(normalize_kr_symbol)
            .ok_or_else(|| "dbfi_reconcile_invalid_cancel_symbol".to_owned())?;
        if kid_sym != expected_symbol {
            return Err("dbfi_reconcile_cancel_symbol_mismatch".to_owned());
        }
        if parse_code_token(kid.get("OrdTrxPtnCode")).as_deref() != Some("8") {
            return Err("dbfi_reconcile_unconfirmed_cancel_row".to_owned());
        }
        let kid_ord = parse_positive_order_no_val(kid.get("OrdNo"))
            .ok_or_else(|| "dbfi_reconcile_invalid_cancel_ord_no".to_owned())?;
        if !seen_kids.insert(kid_ord) {
            return Err("dbfi_reconcile_duplicate_cancel_ord_no".to_owned());
        }
        let kid_qty = parse_whole_u64(kid.get("OrdQty"), "OrdQty")?;
        if kid_qty == 0 {
            return Err("dbfi_reconcile_zero_cancel_qty".to_owned());
        }
        kid_cancels.push((kid_ord.to_string(), kid_qty));
    }
    if remaining == 0 && filled < accepted_qty {
        let Some(cancelled) = verify_kr_rest_cancelled(primary, children, accepted_qty, filled)?
        else {
            return Err("dbfi_reconcile_unconfirmed_cancel".to_owned());
        };
        let events = if kid_cancels.is_empty() {
            vec![(format!("kr-cancel-{accepted_qty}-{cancelled}"), cancelled)]
        } else {
            kid_cancels
        };
        return Ok((cancelled, events));
    }
    sum_kr_open_cancels(primary, own_code.as_deref(), kid_cancels)
}

fn sum_kr_open_cancels(
    primary: &Map<String, Value>,
    own_code: Option<&str>,
    kid_cancels: Vec<(String, u64)>,
) -> Result<(u64, Vec<(String, u64)>), String> {
    let mut cancelled = 0_u64;
    for &(_, q) in &kid_cancels {
        cancelled = cancelled
            .checked_add(q)
            .ok_or_else(|| "dbfi_reconcile_cancel_overflow".to_owned())?;
    }
    if let Some(mrc_val) = first_non_empty(primary, &["MrcQty"]) {
        let mrc = parse_whole_u64(Some(mrc_val), "MrcQty")?;
        if mrc > 0 && own_code != Some("8") && kid_cancels.is_empty() {
            return Err("dbfi_reconcile_unconfirmed_mrc_qty".to_owned());
        }
        if mrc > 0 && !kid_cancels.is_empty() && mrc != cancelled {
            return Err("dbfi_reconcile_cancel_qty_mismatch".to_owned());
        }
        if mrc > 0 && kid_cancels.is_empty() {
            cancelled = mrc;
        }
    }
    Ok((cancelled, kid_cancels))
}

fn evaluate_us_rows(
    account_ref: &str,
    target_order_no: u64,
    expected_symbol: &str,
    rows: &[&Map<String, Value>],
) -> Result<EvaluatedDbfiReconcile, String> {
    let mut primaries = Vec::new();
    let mut children = Vec::new();
    for &row in rows {
        let ord_no = parse_positive_order_no_val(row.get("OrdNo"))
            .ok_or_else(|| "dbfi_reconcile_invalid_ord_no".to_owned())?;
        let parent = parse_optional_parent_order_no(row.get("OrgOrdNo"))?;
        if ord_no == target_order_no && parent.is_none() {
            primaries.push(row);
        } else if parent == Some(target_order_no) && ord_no != target_order_no {
            children.push(row);
        }
    }
    let [primary] = primaries.as_slice() else {
        return Err("dbfi_reconcile_order_not_uniquely_found".to_owned());
    };
    verify_optional_account(primary, account_ref)?;
    let raw_sym = first_non_empty(primary, &["SymCode", "AstkIsuNo"])
        .and_then(Value::as_str)
        .ok_or_else(|| "dbfi_reconcile_missing_symbol".to_owned())?;
    if !is_valid_us_symbol(raw_sym) || raw_sym != expected_symbol {
        return Err("dbfi_reconcile_symbol_mismatch".to_owned());
    }
    if primary.get("CrcyCode").and_then(Value::as_str) != Some("USD") {
        return Err("dbfi_reconcile_currency_mismatch".to_owned());
    }
    let accepted_qty = parse_whole_u64(primary.get("AstkOrdQty"), "AstkOrdQty")?;
    let filled = parse_whole_u64(primary.get("AstkExecQty"), "AstkExecQty")?;
    let remaining = parse_whole_u64(primary.get("AstkOrdRmqty"), "AstkOrdRmqty")?;
    if accepted_qty == 0 {
        return Err("dbfi_reconcile_non_positive_accepted_qty".to_owned());
    }
    let (cancelled, confirmed_cancels) =
        collect_us_cancel_evidence(primary, &children, account_ref, expected_symbol)?;
    Ok(EvaluatedDbfiReconcile {
        order_id: target_order_no.to_string(),
        symbol: raw_sym.to_owned(),
        side: parse_side_code(primary.get("AstkBnsTpCode")),
        accepted_qty,
        filled,
        cancelled,
        remaining,
        confirmed_cancels,
    })
}

fn collect_us_cancel_evidence(
    primary: &Map<String, Value>,
    children: &[&Map<String, Value>],
    account_ref: &str,
    expected_symbol: &str,
) -> Result<(u64, Vec<(String, u64)>), String> {
    let mut seen_kids = BTreeSet::new();
    let mut cancelled = 0_u64;
    let mut events = Vec::new();
    for kid in children {
        verify_optional_account(kid, account_ref)?;
        let kid_sym = first_non_empty(kid, &["SymCode", "AstkIsuNo"])
            .and_then(Value::as_str)
            .ok_or_else(|| "dbfi_reconcile_invalid_cancel_symbol".to_owned())?;
        if kid_sym != expected_symbol {
            return Err("dbfi_reconcile_cancel_symbol_mismatch".to_owned());
        }
        if kid.get("CrcyCode").and_then(Value::as_str) != Some("USD") {
            return Err("dbfi_reconcile_cancel_currency_mismatch".to_owned());
        }
        if parse_code_token(kid.get("OrdTrdTpCode")).as_deref() != Some("2")
            || parse_code_token(kid.get("OrdTrxPtnCode")).as_deref() != Some("8")
        {
            return Err("dbfi_reconcile_unconfirmed_us_cancel".to_owned());
        }
        let kid_ord = parse_positive_order_no_val(kid.get("OrdNo"))
            .ok_or_else(|| "dbfi_reconcile_invalid_cancel_ord_no".to_owned())?;
        if !seen_kids.insert(kid_ord) {
            return Err("dbfi_reconcile_duplicate_cancel_ord_no".to_owned());
        }
        let qty = parse_whole_u64(kid.get("AstkOrdQty"), "AstkOrdQty")?;
        if qty == 0 {
            return Err("dbfi_reconcile_zero_cancel_qty".to_owned());
        }
        cancelled = cancelled
            .checked_add(qty)
            .ok_or_else(|| "dbfi_reconcile_cancel_overflow".to_owned())?;
        events.push((kid_ord.to_string(), qty));
    }
    if events.is_empty() {
        if let Some(v) = first_non_empty(primary, &["AstkCncQty", "MrcQty"]) {
            let c = parse_whole_u64(Some(v), "AstkCncQty")?;
            if c > 0 {
                if parse_code_token(primary.get("OrdTrxPtnCode")).as_deref() != Some("8") {
                    return Err("dbfi_reconcile_unconfirmed_us_cancel".to_owned());
                }
                cancelled = c;
                events.push((format!("us-cancel-{c}"), c));
            }
        }
    }
    Ok((cancelled, events))
}

fn verify_optional_account(row: &Map<String, Value>, expected: &str) -> Result<(), String> {
    if let Some(acnt) = first_non_empty(row, &["AcntNo"]).and_then(Value::as_str) {
        if acnt.trim() != expected {
            return Err("dbfi_reconcile_row_account_mismatch".to_owned());
        }
    }
    Ok(())
}
