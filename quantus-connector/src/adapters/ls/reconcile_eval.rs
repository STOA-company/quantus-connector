//! Pure LS KR (`t0425`) and US (`COSAQ00102`) reconciliation row evaluation and cancel proofs.
//!
//! Strictly forbids fabricating `cancelled = ordered - filled` and deduplicates repeated cancel
//! rows across pages by canonical cancel order ID.
use std::collections::BTreeMap;

use serde_json::{Map, Value};

use crate::{
    adapters::ls::{
        env::LsUsVenue,
        parse::{
            canonical_ls_order_id_val, is_ls_rejected_label, is_valid_us_symbol,
            normalize_kr_symbol, parse_optional_parent_order_id, parse_us_rejection_fields,
            parse_whole_u64, required_str,
        },
        read_parse_orders::{index_kr_order_rows, kr_cancel_child_qty},
        read_parse_orders_us::{index_us_order_rows, us_cancel_child_qty},
    },
    order::OrderSide,
};

pub(crate) struct EvaluatedLsReconcile {
    pub(crate) canonical_order_id: String,
    pub(crate) symbol: String,
    pub(crate) accepted_qty: u64,
    pub(crate) filled: u64,
    pub(crate) cancelled: u64,
    pub(crate) remaining: u64,
    pub(crate) confirmed_cancels: Vec<(String, u64)>,
}

/// Evaluates raw KR `t0425OutBlock1` rows for one canonical order ID and symbol.
pub(crate) fn evaluate_kr_reconcile_rows(
    target_canonical: &str,
    expected_symbol: &str,
    rows: &[&Map<String, Value>],
) -> Result<EvaluatedLsReconcile, String> {
    let normalized = canonicalize_history_ids(rows, "ordno", "orgordno")?;
    let rows: Vec<_> = normalized.iter().collect();
    let (by_parent, _) = index_kr_order_rows(&rows)?;
    let primary = find_primary(&rows, target_canonical, "ordno", "orgordno")?;
    let sym = normalize_kr_symbol(required_str(primary, "expcode")?)
        .ok_or_else(|| "ls_reconcile_invalid_symbol".to_owned())?;
    if sym != expected_symbol {
        return Err("ls_reconcile_symbol_mismatch".to_owned());
    }
    if is_ls_rejected_label(primary.get("status")) {
        return Err("ls_reconcile_parent_rejected".to_owned());
    }
    let accepted_qty = parse_whole_u64(primary.get("qty"), "qty")?;
    let filled = parse_whole_u64(primary.get("cheqty"), "cheqty")?;
    let remaining = parse_whole_u64(primary.get("ordrem"), "ordrem")?;
    if accepted_qty == 0 {
        return Err("ls_reconcile_non_positive_accepted_qty".to_owned());
    }
    let (cancelled, confirmed_cancels) =
        collect_kr_confirmed_cancels(target_canonical, expected_symbol, &by_parent)?;
    if remaining == 0 && filled < accepted_qty && cancelled == 0 {
        return Err("ls_reconcile_unconfirmed_kr_cancel_qty".to_owned());
    }
    Ok(EvaluatedLsReconcile {
        canonical_order_id: target_canonical.to_owned(),
        symbol: sym,
        accepted_qty,
        filled,
        cancelled,
        remaining,
        confirmed_cancels,
    })
}

fn collect_kr_confirmed_cancels(
    root_id: &str,
    expected_symbol: &str,
    by_parent: &BTreeMap<String, Vec<&Map<String, Value>>>,
) -> Result<(u64, Vec<(String, u64)>), String> {
    let direct_rows = by_parent.get(root_id).cloned().unwrap_or_default();
    let mut deduped: BTreeMap<String, u64> = BTreeMap::new();
    for row in direct_rows {
        let child_id = canonical_ls_order_id_val(row.get("ordno"))
            .ok_or_else(|| "ls_reconcile_invalid_cancel_ord_no".to_owned())?;
        if child_id == root_id {
            return Err("ls_reconcile_cyclic_order_chain".to_owned());
        }
        if by_parent.contains_key(&child_id) {
            return Err("ls_reconcile_unverified_correction_chain".to_owned());
        }
        let child_sym = normalize_kr_symbol(required_str(row, "expcode")?)
            .ok_or_else(|| "ls_reconcile_invalid_cancel_symbol".to_owned())?;
        if child_sym != expected_symbol {
            return Err("ls_reconcile_cancel_symbol_mismatch".to_owned());
        }
        let c_qty = kr_cancel_child_qty(row)
            .ok_or_else(|| "ls_reconcile_unconfirmed_kr_cancel_row".to_owned())?;
        if let Some(&prev_qty) = deduped.get(&child_id) {
            if prev_qty != c_qty {
                return Err("ls_reconcile_conflicting_duplicate_cancel".to_owned());
            }
        } else {
            deduped.insert(child_id, c_qty);
        }
    }
    sum_deduped_cancels(deduped)
}

/// Evaluates raw US `COSAQ00102OutBlock3` rows for one canonical order ID, venue, and symbol.
///
/// Requires explicit exchange-confirmed US cancel rows (`OrdPtnCode == "08"`, `CnfQty > 0`).
/// Never fabricates `cancelled = OrdQty - AllExecQty` when `UnercQty == 0` lacks cancel proof.
pub(crate) fn evaluate_us_reconcile_rows(
    bound_account: &str,
    venue: LsUsVenue,
    target_canonical: &str,
    expected_symbol: &str,
    expected_side: OrderSide,
    rows: &[&Map<String, Value>],
) -> Result<EvaluatedLsReconcile, String> {
    let expected_mkt = venue.as_mkt_code();
    let normalized = canonicalize_history_ids(rows, "OrdNo", "OrgOrdNo")?;
    let rows: Vec<_> = normalized.iter().collect();
    let (by_parent, _) =
        index_us_order_rows(&rows, venue, Some(bound_account)).map_err(|reason| {
            if reason == "ls_us_order_account_mismatch" {
                "ls_reconcile_row_account_mismatch".to_owned()
            } else {
                reason
            }
        })?;
    let primary = find_primary(&rows, target_canonical, "OrdNo", "OrgOrdNo")?;
    verify_us_row_identity(primary, expected_symbol, expected_mkt)?;
    if !us_row_side_matches(primary, expected_side) {
        return Err("ls_reconcile_side_mismatch".to_owned());
    }
    let (rejected, rejected_qty) = parse_us_rejection_fields(primary)?;
    if rejected || rejected_qty.is_some_and(|qty| qty > 0) {
        return Err("ls_reconcile_parent_rejected".to_owned());
    }
    let accepted_qty = parse_whole_u64(primary.get("OrdQty"), "OrdQty")?;
    let filled = parse_whole_u64(primary.get("AllExecQty"), "AllExecQty")?;
    let remaining = parse_whole_u64(primary.get("UnercQty"), "UnercQty")?;
    if accepted_qty == 0 {
        return Err("ls_reconcile_non_positive_accepted_qty".to_owned());
    }
    let (cancelled, confirmed_cancels) =
        collect_us_confirmed_cancels(target_canonical, expected_symbol, expected_mkt, &by_parent)?;
    if remaining == 0 && filled < accepted_qty && cancelled == 0 {
        return Err("ls_reconcile_unconfirmed_us_cancel_qty".to_owned());
    }
    Ok(EvaluatedLsReconcile {
        canonical_order_id: target_canonical.to_owned(),
        symbol: expected_symbol.to_owned(),
        accepted_qty,
        filled,
        cancelled,
        remaining,
        confirmed_cancels,
    })
}

fn collect_us_confirmed_cancels(
    root_id: &str,
    expected_symbol: &str,
    expected_mkt: &str,
    by_parent: &BTreeMap<String, Vec<&Map<String, Value>>>,
) -> Result<(u64, Vec<(String, u64)>), String> {
    let direct_rows = by_parent.get(root_id).cloned().unwrap_or_default();
    let mut deduped = BTreeMap::new();
    for row in direct_rows {
        let child_id = canonical_ls_order_id_val(row.get("OrdNo"))
            .ok_or_else(|| "ls_reconcile_invalid_cancel_ord_no".to_owned())?;
        if child_id == root_id {
            return Err("ls_reconcile_cyclic_order_chain".to_owned());
        }
        if by_parent.contains_key(&child_id) {
            return Err("ls_reconcile_unverified_correction_chain".to_owned());
        }
        verify_us_row_identity(row, expected_symbol, expected_mkt)?;
        let ptn = row.get("OrdPtnCode").and_then(Value::as_str);
        if ptn != Some("08") {
            return Err("ls_reconcile_unconfirmed_us_cancel_row".to_owned());
        }
        let cnf_qty = us_cancel_child_qty(row)
            .ok_or_else(|| "ls_reconcile_unconfirmed_us_cancel_qty".to_owned())?;
        if let Some(&(_, previous)) = deduped.get(&child_id) {
            if previous != row {
                return Err("ls_reconcile_conflicting_duplicate_cancel".to_owned());
            }
        } else {
            deduped.insert(child_id, (cnf_qty, row));
        }
    }
    sum_deduped_cancels(deduped.into_iter().map(|(id, (qty, _))| (id, qty)))
}

fn sum_deduped_cancels(
    deduped: impl IntoIterator<Item = (String, u64)>,
) -> Result<(u64, Vec<(String, u64)>), String> {
    let mut total = 0_u64;
    let mut events = Vec::new();
    for (id, qty) in deduped {
        total = total
            .checked_add(qty)
            .ok_or_else(|| "ls_reconcile_cancel_overflow".to_owned())?;
        events.push((id, qty));
    }
    Ok((total, events))
}

/// Whether an original US row carries the `OrdPtnCode` LS uses for `side` (`01` sell, `02` buy).
pub(crate) fn us_row_side_matches(row: &Map<String, Value>, side: OrderSide) -> bool {
    let code = match side {
        OrderSide::Sell => "01",
        OrderSide::Buy => "02",
    };
    row.get("OrdPtnCode")
        .and_then(Value::as_str)
        .is_some_and(|raw| raw.trim() == code)
}

fn verify_us_row_identity(
    row: &Map<String, Value>,
    expected_symbol: &str,
    expected_mkt: &str,
) -> Result<(), String> {
    let raw_sym = required_str(row, "ShtnIsuNo")?;
    if !is_valid_us_symbol(raw_sym) || raw_sym != expected_symbol {
        return Err("ls_reconcile_symbol_mismatch".to_owned());
    }
    if required_str(row, "CrcyCode")? != "USD" {
        return Err("ls_reconcile_currency_mismatch".to_owned());
    }
    if required_str(row, "OrdMktCode")? != expected_mkt {
        return Err("ls_reconcile_venue_mismatch".to_owned());
    }
    Ok(())
}

fn find_primary<'a>(
    rows: &[&'a Map<String, Value>],
    target: &str,
    order_id_field: &str,
    parent_field: &str,
) -> Result<&'a Map<String, Value>, String> {
    let mut primary = None;
    for &row in rows {
        if canonical_ls_order_id_val(row.get(order_id_field)).as_deref() == Some(target)
            && parse_optional_parent_order_id(row.get(parent_field))?.is_none()
        {
            if primary.is_some_and(|previous| previous != row) {
                return Err("ls_reconcile_conflicting_duplicate_order".to_owned());
            }
            primary = Some(row);
        }
    }
    primary.ok_or_else(|| "ls_reconcile_order_not_found".to_owned())
}

// Inquiry pages can repeat a row with an equivalent zero-padded or numeric order ID.
pub(super) fn canonicalize_history_ids(
    rows: &[&Map<String, Value>],
    id_field: &str,
    parent_field: &str,
) -> Result<Vec<Map<String, Value>>, String> {
    rows.iter()
        .map(|row| {
            let id = canonical_ls_order_id_val(row.get(id_field))
                .ok_or_else(|| "ls_reconcile_invalid_order_id".to_owned())?;
            let parent = parse_optional_parent_order_id(row.get(parent_field))?;
            let mut normalized = (*row).clone();
            normalized.insert(id_field.to_owned(), Value::String(id));
            normalized.insert(
                parent_field.to_owned(),
                Value::String(parent.unwrap_or_else(|| "0".to_owned())),
            );
            Ok(normalized)
        })
        .collect()
}
