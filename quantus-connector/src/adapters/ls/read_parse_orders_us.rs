//! Strict LS Securities US (`COSAQ00102`) order-page row parser.
use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::{
    adapters::ls::{
        env::LsUsVenue,
        parse::{
            canonical_ls_order_id_val, currency_for_market, is_valid_us_symbol,
            normalize_account_no, parse_optional_parent_order_id, parse_optional_positive_price,
            parse_us_rejection_fields, parse_whole_u64, required_str, u64_to_qty,
        },
        read_orders::collect_us_order_rows,
        read_parse_orders::push_deduped_order,
        types::{LsOrderLifecycleStatus, LsOrderRow},
    },
    core::Market,
};

struct UsRowMeta<'a> {
    row: &'a Map<String, Value>,
    ord_id: &'a str,
    sym: &'a str,
    parent: Option<&'a str>,
    qty: u64,
    filled: u64,
    remaining: u64,
}

/// Extracts the exchange-confirmed cancelled quantity from a US `COSAQ00102` child cancel row
/// (`OrdPtnCode == "08"`, `CnfQty > 0`, `CnfQty <= OrdQty`, `AllExecQty == 0`, `UnercQty == 0`).
pub(crate) fn us_cancel_child_qty(row: &Map<String, Value>) -> Option<u64> {
    if row.get("OrdPtnCode").and_then(Value::as_str) != Some("08") {
        return None;
    }
    let (rejected_marker, rjt_qty) = parse_us_rejection_fields(row).ok()?;
    if rejected_marker || rjt_qty.is_some_and(|r| r > 0) {
        return None;
    }
    let ord_qty = parse_whole_u64(row.get("OrdQty"), "OrdQty").ok()?;
    let exec_qty = parse_whole_u64(row.get("AllExecQty"), "AllExecQty").ok()?;
    let unerc_qty = parse_whole_u64(row.get("UnercQty"), "UnercQty").ok()?;
    let cnf_qty = parse_whole_u64(row.get("CnfQty"), "CnfQty").ok()?;
    (ord_qty > 0 && cnf_qty > 0 && cnf_qty <= ord_qty && exec_qty == 0 && unerc_qty == 0)
        .then_some(cnf_qty)
}

pub(crate) fn parse_us_order_pages(
    pages: &[Map<String, Value>],
    venue: LsUsVenue,
    bound_account: Option<&str>,
    filter_sym: Option<&str>,
) -> Result<Vec<LsOrderRow>, String> {
    let usd = currency_for_market(Market::Us)?;
    let rows = collect_us_order_rows(pages)?;
    let (children, root_symbols) = index_us_order_rows(&rows, venue, bound_account)?;
    let mut seen_orders: BTreeMap<String, (LsOrderRow, &Map<String, Value>)> = BTreeMap::new();
    let mut out = Vec::new();
    for &row in &rows {
        let code = required_str(row, "ShtnIsuNo")?;
        let ord_id = canonical_ls_order_id_val(row.get("OrdNo"))
            .ok_or_else(|| "ls_invalid_us_ord_no".to_owned())?;
        let parent = parse_optional_parent_order_id(row.get("OrgOrdNo"))?;
        let qty = parse_whole_u64(row.get("OrdQty"), "OrdQty")?;
        let filled = parse_whole_u64(row.get("AllExecQty"), "AllExecQty")?;
        let remaining = parse_whole_u64(row.get("UnercQty"), "UnercQty")?;
        if qty == 0 || filled.saturating_add(remaining) > qty {
            return Err("ls_inconsistent_us_order_quantities".to_owned());
        }
        let price = parse_optional_positive_price(row.get("OvrsOrdPrc"), &usd, "OvrsOrdPrc")?;
        let meta = UsRowMeta {
            row,
            ord_id: &ord_id,
            sym: code,
            parent: parent.as_deref(),
            qty,
            filled,
            remaining,
        };
        let (status, confirmed_cancelled) = classify_us_order_row(&meta, &children, &root_symbols)?;
        let built = LsOrderRow {
            order_id: ord_id,
            original_order_id: parent,
            symbol: code.to_owned(),
            market: Market::Us,
            venue_code: Some(venue.as_venue_code().to_owned()),
            quantity: Some(u64_to_qty(qty, "OrdQty")?),
            filled: Some(u64_to_qty(filled, "AllExecQty")?),
            confirmed_cancelled: u64_to_qty(confirmed_cancelled, "cancelled")?,
            remaining: u64_to_qty(remaining, "UnercQty")?,
            price,
            fill_price: None,
            status,
        };
        push_deduped_order(&mut seen_orders, &mut out, (built, row), filter_sym)?;
    }
    Ok(out)
}

type UsOrderIndex<'a> = (
    BTreeMap<String, Vec<&'a Map<String, Value>>>,
    BTreeMap<String, String>,
);

pub(super) fn index_us_order_rows<'a>(
    rows: &[&'a Map<String, Value>],
    venue: LsUsVenue,
    bound_account: Option<&str>,
) -> Result<UsOrderIndex<'a>, String> {
    let expected_mkt = venue.as_mkt_code();
    let mut children: BTreeMap<String, Vec<&Map<String, Value>>> = BTreeMap::new();
    let mut ord_parents: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut root_symbols: BTreeMap<String, String> = BTreeMap::new();
    for &row in rows {
        verify_us_order_row_identity(row, expected_mkt, bound_account)?;
        let code = required_str(row, "ShtnIsuNo")?;
        let ord_id = canonical_ls_order_id_val(row.get("OrdNo"))
            .ok_or_else(|| "ls_invalid_us_ord_no".to_owned())?;
        let parent = parse_optional_parent_order_id(row.get("OrgOrdNo"))?;
        if let Some(prev_parent) = ord_parents.get(&ord_id) {
            if prev_parent != &parent {
                return Err("ls_us_cancel_child_parent_conflict".to_owned());
            }
        } else {
            ord_parents.insert(ord_id.clone(), parent.clone());
        }
        if let Some(parent_id) = parent {
            if parent_id == ord_id {
                return Err("ls_cyclic_or_duplicate_order_chain".to_owned());
            }
            children.entry(parent_id).or_default().push(row);
        } else if let Some(prev_sym) = root_symbols.get(&ord_id) {
            if prev_sym != code {
                return Err("ls_duplicate_conflicting_order_id".to_owned());
            }
        } else {
            root_symbols.insert(ord_id, code.to_owned());
        }
    }
    Ok((children, root_symbols))
}

fn verify_us_order_row_identity(
    row: &Map<String, Value>,
    expected_mkt: &str,
    bound_account: Option<&str>,
) -> Result<(), String> {
    if let (Some(bound), Some(acnt)) = (
        bound_account,
        row.get("AcntNo")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty()),
    ) {
        if normalize_account_no(acnt) != normalize_account_no(bound) {
            return Err("ls_us_order_account_mismatch".to_owned());
        }
    }
    let code = required_str(row, "ShtnIsuNo")?;
    if !is_valid_us_symbol(code) {
        return Err("ls_invalid_us_order_symbol".to_owned());
    }
    if required_str(row, "CrcyCode")? != "USD" || required_str(row, "OrdMktCode")? != expected_mkt {
        return Err("ls_us_order_identity_mismatch".to_owned());
    }
    Ok(())
}

fn classify_us_order_row(
    meta: &UsRowMeta<'_>,
    children: &BTreeMap<String, Vec<&Map<String, Value>>>,
    root_symbols: &BTreeMap<String, String>,
) -> Result<(LsOrderLifecycleStatus, u64), String> {
    let (rejected_marker, rjt_qty) = parse_us_rejection_fields(meta.row)?;
    let has_reject_signal = rejected_marker || rjt_qty.is_some_and(|r| r > 0);
    if let Some(parent_id) = meta.parent {
        if !has_reject_signal
            && !children.contains_key(meta.ord_id)
            && root_symbols.get(parent_id).is_some_and(|s| s == meta.sym)
        {
            if let Some(cnf_qty) = us_cancel_child_qty(meta.row) {
                return Ok((LsOrderLifecycleStatus::Cancelled, cnf_qty));
            }
        }
        return Ok((LsOrderLifecycleStatus::Unknown, 0));
    }
    let confirmed_cancelled = sum_us_confirmed_cancels(meta.ord_id, meta.sym, children)?;
    if has_reject_signal {
        let rjt_matches = rjt_qty.is_none_or(|r| (r == 0 && rejected_marker) || r == meta.qty);
        if meta.filled == 0
            && meta.remaining == 0
            && confirmed_cancelled == 0
            && !children.contains_key(meta.ord_id)
            && rjt_matches
        {
            return Ok((LsOrderLifecycleStatus::Rejected, 0));
        }
        return Err("ls_us_order_conservation_unverified".to_owned());
    }
    let accounted = meta
        .filled
        .checked_add(confirmed_cancelled)
        .and_then(|s| s.checked_add(meta.remaining));
    if accounted != Some(meta.qty) {
        return Err("ls_us_order_conservation_unverified".to_owned());
    }
    let status = if meta.remaining == 0 {
        if confirmed_cancelled > 0 {
            LsOrderLifecycleStatus::Cancelled
        } else {
            LsOrderLifecycleStatus::Filled
        }
    } else if meta.filled == 0 && confirmed_cancelled == 0 {
        LsOrderLifecycleStatus::Open
    } else {
        LsOrderLifecycleStatus::Partial
    };
    Ok((status, confirmed_cancelled))
}

fn sum_us_confirmed_cancels(
    root_id: &str,
    root_sym: &str,
    children: &BTreeMap<String, Vec<&Map<String, Value>>>,
) -> Result<u64, String> {
    let Some(direct) = children.get(root_id) else {
        return Ok(0);
    };
    let mut deduped: BTreeMap<String, (Option<u64>, &Map<String, Value>)> = BTreeMap::new();
    for &child in direct {
        let child_id = canonical_ls_order_id_val(child.get("OrdNo"))
            .ok_or_else(|| "ls_invalid_us_ord_no".to_owned())?;
        if child_id == root_id || children.contains_key(&child_id) {
            return Err("ls_cyclic_or_duplicate_order_chain".to_owned());
        }
        if required_str(child, "ShtnIsuNo")? != root_sym {
            return Err("ls_us_order_identity_mismatch".to_owned());
        }
        let cnf_qty = us_cancel_child_qty(child);
        if let Some(&(prev_qty, prev_raw)) = deduped.get(&child_id) {
            if prev_qty != cnf_qty || prev_raw != child {
                return Err("ls_us_order_conflicting_duplicate_cancel".to_owned());
            }
        } else {
            deduped.insert(child_id, (cnf_qty, child));
        }
    }
    let mut total = 0_u64;
    for (qty, _) in deduped.into_values() {
        if let Some(q) = qty {
            total = total
                .checked_add(q)
                .ok_or_else(|| "ls_cancel_qty_overflow".to_owned())?;
        }
    }
    Ok(total)
}
