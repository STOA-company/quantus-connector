//! Strict LS Securities KR (`t0425`) order-page row parser (re-exports US `COSAQ00102` parser).
use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value};

pub(crate) use crate::adapters::ls::read_parse_orders_us::parse_us_order_pages;
use crate::{
    adapters::ls::{
        parse::{
            canonical_ls_order_id_val, currency_for_market, is_ls_rejected_label,
            normalize_kr_symbol, parse_optional_parent_order_id, parse_optional_positive_price,
            parse_whole_u64, required_str, u64_to_qty,
        },
        read_orders::collect_kr_order_rows,
        types::{LsOrderLifecycleStatus, LsOrderRow},
    },
    core::Market,
};

struct KrRowMeta<'a> {
    row: &'a Map<String, Value>,
    ord_id: &'a str,
    sym: &'a str,
    parent: Option<&'a str>,
    qty: Option<u64>,
    filled: Option<u64>,
    remaining: u64,
}

pub(crate) fn kr_cancel_child_qty(row: &Map<String, Value>) -> Option<u64> {
    if is_ls_rejected_label(row.get("status")) {
        return None;
    }
    let qty = parse_whole_u64(row.get("qty"), "qty").ok()?;
    let done = parse_whole_u64(row.get("cheqty"), "cheqty").ok()?;
    let left = parse_whole_u64(row.get("ordrem"), "ordrem").ok()?;
    let confirmed = parse_whole_u64(row.get("cfmqty"), "cfmqty").ok()?;
    (qty > 0 && done == 0 && left == 0 && confirmed == qty).then_some(confirmed)
}

pub(super) type KrOrderIndex<'a> = (
    BTreeMap<String, Vec<&'a Map<String, Value>>>,
    BTreeMap<String, String>,
);

pub(super) fn index_kr_order_rows<'a>(
    rows: &[&'a Map<String, Value>],
) -> Result<KrOrderIndex<'a>, String> {
    let mut children: BTreeMap<String, Vec<&'a Map<String, Value>>> = BTreeMap::new();
    let mut child_cancels: BTreeMap<String, &'a Map<String, Value>> = BTreeMap::new();
    let mut root_symbols: BTreeMap<String, String> = BTreeMap::new();
    for &row in rows {
        let ord_id = canonical_ls_order_id_val(row.get("ordno"))
            .ok_or_else(|| "ls_invalid_t0425_ordno".to_owned())?;
        let sym = normalize_kr_symbol(required_str(row, "expcode")?)
            .ok_or_else(|| "ls_invalid_t0425_expcode".to_owned())?;
        if let Some(parent) = parse_optional_parent_order_id(row.get("orgordno"))? {
            if parent == ord_id {
                return Err("ls_cyclic_or_duplicate_order_chain".to_owned());
            }
            if root_symbols.contains_key(&ord_id) {
                return Err("ls_kr_child_cancel_global_conflict".to_owned());
            }
            if let Some(&prev_raw) = child_cancels.get(&ord_id) {
                if prev_raw != row {
                    return Err("ls_kr_child_cancel_global_conflict".to_owned());
                }
            } else {
                child_cancels.insert(ord_id, row);
                children.entry(parent).or_default().push(row);
            }
        } else {
            if child_cancels.contains_key(&ord_id) {
                return Err("ls_kr_child_cancel_global_conflict".to_owned());
            }
            if let Some(prev_sym) = root_symbols.get(&ord_id) {
                if prev_sym != &sym {
                    return Err("ls_duplicate_conflicting_order_id".to_owned());
                }
            } else {
                root_symbols.insert(ord_id, sym);
            }
        }
    }
    Ok((children, root_symbols))
}

pub(crate) fn parse_kr_order_pages(
    pages: &[Map<String, Value>],
    filter_sym: Option<&str>,
) -> Result<Vec<LsOrderRow>, String> {
    let krw = currency_for_market(Market::Kr)?;
    let rows = collect_kr_order_rows(pages)?;
    let (children, root_symbols) = index_kr_order_rows(&rows)?;
    let mut seen_orders: BTreeMap<String, (LsOrderRow, &Map<String, Value>)> = BTreeMap::new();
    let mut out = Vec::new();
    for &row in &rows {
        let ord_id = canonical_ls_order_id_val(row.get("ordno"))
            .ok_or_else(|| "ls_invalid_t0425_ordno".to_owned())?;
        let parent = parse_optional_parent_order_id(row.get("orgordno"))?;
        let sym = normalize_kr_symbol(required_str(row, "expcode")?)
            .ok_or_else(|| "ls_invalid_t0425_expcode".to_owned())?;
        let descendants = collect_kr_descendants(&ord_id, &children)?;
        let qty = row
            .get("qty")
            .map(|v| parse_whole_u64(Some(v), "qty"))
            .transpose()?;
        let filled = row
            .get("cheqty")
            .map(|v| parse_whole_u64(Some(v), "cheqty"))
            .transpose()?;
        let remaining = parse_whole_u64(row.get("ordrem"), "ordrem")?;
        let price = parse_optional_positive_price(row.get("price"), &krw, "price")?;
        if let Some(q) = qty {
            if q == 0 || remaining > q || filled.is_some_and(|f| f.saturating_add(remaining) > q) {
                return Err("ls_inconsistent_kr_order_quantities".to_owned());
            }
        }
        let meta = KrRowMeta {
            row,
            ord_id: &ord_id,
            sym: &sym,
            parent: parent.as_deref(),
            qty,
            filled,
            remaining,
        };
        let (status, confirmed_cancelled) =
            classify_kr_order_row(&meta, &descendants, &root_symbols)?;
        let built = LsOrderRow {
            order_id: ord_id,
            original_order_id: parent,
            symbol: sym,
            market: Market::Kr,
            venue_code: Some("KRX".to_owned()),
            quantity: qty.map(|q| u64_to_qty(q, "qty")).transpose()?,
            filled: filled.map(|f| u64_to_qty(f, "cheqty")).transpose()?,
            confirmed_cancelled: u64_to_qty(confirmed_cancelled, "cancelled")?,
            remaining: u64_to_qty(remaining, "ordrem")?,
            price,
            fill_price: None,
            status,
        };
        push_deduped_order(&mut seen_orders, &mut out, (built, row), filter_sym)?;
    }
    Ok(out)
}

pub(super) fn push_deduped_order<'a>(
    seen_orders: &mut BTreeMap<String, (LsOrderRow, &'a Map<String, Value>)>,
    out: &mut Vec<LsOrderRow>,
    entry: (LsOrderRow, &'a Map<String, Value>),
    filter_sym: Option<&str>,
) -> Result<(), String> {
    let (built, raw_row) = entry;
    if let Some((prev_row, prev_raw)) = seen_orders.get(&built.order_id) {
        if prev_row == &built && *prev_raw == raw_row {
            return Ok(());
        }
        return Err("ls_duplicate_conflicting_order_id".to_owned());
    }
    let include = filter_sym.is_none_or(|f| built.symbol == f);
    seen_orders.insert(built.order_id.clone(), (built.clone(), raw_row));
    if include {
        out.push(built);
    }
    Ok(())
}

fn collect_kr_descendants<'a>(
    root_id: &str,
    children: &BTreeMap<String, Vec<&'a Map<String, Value>>>,
) -> Result<Vec<&'a Map<String, Value>>, String> {
    let mut pending = children.get(root_id).cloned().unwrap_or_default();
    let mut seen = BTreeSet::new();
    seen.insert(root_id.to_owned());
    let mut descendants = Vec::new();
    while let Some(child) = pending.pop() {
        let num = canonical_ls_order_id_val(child.get("ordno"))
            .ok_or_else(|| "ls_invalid_child_ordno".to_owned())?;
        if !seen.insert(num.clone()) {
            return Err("ls_cyclic_or_duplicate_order_chain".to_owned());
        }
        descendants.push(child);
        if let Some(next) = children.get(&num) {
            pending.extend(next.iter().copied());
        }
    }
    Ok(descendants)
}

fn classify_kr_order_row(
    meta: &KrRowMeta<'_>,
    descendants: &[&Map<String, Value>],
    root_symbols: &BTreeMap<String, String>,
) -> Result<(LsOrderLifecycleStatus, u64), String> {
    let (Some(q), Some(f)) = (meta.qty, meta.filled) else {
        return Ok((LsOrderLifecycleStatus::Unknown, 0));
    };
    if is_ls_rejected_label(meta.row.get("status")) {
        return if meta.parent.is_none() && descendants.is_empty() && f == 0 && meta.remaining == 0 {
            Ok((LsOrderLifecycleStatus::Rejected, 0))
        } else {
            Ok((LsOrderLifecycleStatus::Unknown, 0))
        };
    }
    if let Some(parent_id) = meta.parent {
        if descendants.is_empty() && root_symbols.get(parent_id).is_some_and(|s| s == meta.sym) {
            if let Some(c_qty) = kr_cancel_child_qty(meta.row) {
                return Ok((LsOrderLifecycleStatus::Cancelled, c_qty));
            }
        }
        return Ok((LsOrderLifecycleStatus::Unknown, 0));
    }
    if !descendants.is_empty() {
        let mut sum = 0_u64;
        for &child in descendants {
            let child_parent = parse_optional_parent_order_id(child.get("orgordno"))?;
            let child_sym = normalize_kr_symbol(required_str(child, "expcode")?)
                .ok_or_else(|| "ls_invalid_child_expcode".to_owned())?;
            if child_parent.as_deref() != Some(meta.ord_id) || child_sym != meta.sym {
                return Ok((LsOrderLifecycleStatus::Unknown, 0));
            }
            let Some(c_qty) = kr_cancel_child_qty(child) else {
                return Ok((LsOrderLifecycleStatus::Unknown, 0));
            };
            sum = sum
                .checked_add(c_qty)
                .ok_or_else(|| "ls_cancel_qty_overflow".to_owned())?;
        }
        let accounted = f
            .checked_add(sum)
            .and_then(|s| s.checked_add(meta.remaining));
        if accounted != Some(q) {
            return Ok((LsOrderLifecycleStatus::Unknown, 0));
        }
        let status = if meta.remaining == 0 {
            LsOrderLifecycleStatus::Cancelled
        } else {
            LsOrderLifecycleStatus::Partial
        };
        return Ok((status, sum));
    }
    if f == q && meta.remaining == 0 {
        Ok((LsOrderLifecycleStatus::Filled, 0))
    } else if f > 0 && meta.remaining > 0 && f.checked_add(meta.remaining) == Some(q) {
        Ok((LsOrderLifecycleStatus::Partial, 0))
    } else if f == 0 && meta.remaining == q {
        Ok((LsOrderLifecycleStatus::Open, 0))
    } else {
        Ok((LsOrderLifecycleStatus::Unknown, 0))
    }
}
