//! Child-order aggregation, duplicate-parent guard, and row parsing helpers for Meritz orders.
use std::collections::BTreeMap;

use qb_types::{Currency, Price};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::meritz::{
        parse::{
            normalize_kr_symbol, parse_meritz_order_no_val, parse_non_negative_decimal,
            parse_optional_positive_price, parse_whole_u64,
        },
        read_orders::EvaluatedMeritzOrder,
        types::MeritzOrderLifecycleStatus,
    },
    order::OrderSide,
};

#[derive(Default)]
pub(crate) struct ChildTotals {
    pub(crate) cancelled: Decimal,
    pub(crate) confirmed_cancels: BTreeMap<String, Decimal>,
    pub(crate) modified: bool,
    pub(crate) unreceived_or_unknown: bool,
}

impl ChildTotals {
    fn add_cancel(&mut self, id: String, qty: Decimal) -> Result<(), String> {
        if let Some(previous) = self.confirmed_cancels.get(&id) {
            return if *previous == qty {
                Ok(())
            } else {
                Err("meritz_conflicting_cancel_qty".to_owned())
            };
        }
        self.cancelled = self
            .cancelled
            .checked_add(qty)
            .ok_or_else(|| "meritz_cancel_qty_overflow".to_owned())?;
        self.confirmed_cancels.insert(id, qty);
        Ok(())
    }
}

pub(crate) struct UsStatusMut<'a> {
    pub(crate) children: &'a mut ChildTotals,
    pub(crate) status: &'a mut MeritzOrderLifecycleStatus,
    pub(crate) remaining: &'a mut Option<Decimal>,
}

pub(crate) fn collect_kr_children(
    parent_symbol: &str,
    children: Option<&Vec<&Map<String, Value>>>,
) -> Result<ChildTotals, String> {
    let mut totals = ChildTotals::default();
    for other in children.into_iter().flatten() {
        let child_symbol = row_str(other, "iscd").and_then(normalize_kr_symbol);
        if child_symbol.as_deref() != Some(parent_symbol) {
            totals.unreceived_or_unknown = true;
            continue;
        }
        let stat = row_str(other, "oder_pros_stat_cls_code");
        if stat == Some("3") {
            continue;
        }
        if !matches!(stat, Some("1" | "2")) {
            totals.unreceived_or_unknown = true;
            continue;
        }
        if row_str(other, "rctf_cncl_cls_code") != Some("3") {
            totals.modified = true;
            continue;
        }
        let (_, id) = parse_meritz_order_no_val(other.get("oder_no"))
            .ok_or_else(|| "meritz_kr_invalid_cancel_oder_no".to_owned())?;
        let qty = Decimal::from(parse_whole_u64(other.get("cncl_qty"), "cncl_qty")?);
        totals.add_cancel(id, qty)?;
    }
    Ok(totals)
}

pub(crate) fn collect_us_children(
    children: Option<&Vec<&Map<String, Value>>>,
) -> Result<ChildTotals, String> {
    let mut totals = ChildTotals::default();
    for other in children.into_iter().flatten() {
        let stat = row_str(other, "ovrs_stck_oder_stat_cls_code");
        if matches!(stat, Some("1" | "2")) {
            continue;
        }
        if !matches!(stat, Some("0" | "3")) {
            totals.unreceived_or_unknown = true;
            continue;
        }
        if row_str(other, "oder_rctf_cncl_cls_code") != Some("2") {
            totals.modified = true;
            continue;
        }
        let (_, id) = parse_meritz_order_no_val(other.get("oder_no"))
            .ok_or_else(|| "meritz_us_invalid_cancel_oder_no".to_owned())?;
        let qty = parse_non_negative_decimal(other.get("oder_dqty"), "oder_dqty")?;
        totals.add_cancel(id, qty)?;
    }
    Ok(totals)
}

/// Event id for the remainder the venue cancels on its own at the end of a US session.
pub(crate) const MERITZ_US_AUTO_CANCEL_ID: &str = "us-auto-cancel";

pub(crate) fn apply_us_stat_and_modify(
    stat: Option<&str>,
    quantity: Decimal,
    filled: Decimal,
    state: &mut UsStatusMut<'_>,
) {
    if !matches!(stat, Some("0" | "1" | "2" | "3"))
        || state.children.modified
        || state.children.unreceived_or_unknown
    {
        *state.status = MeritzOrderLifecycleStatus::Unknown;
        *state.remaining = None;
        return;
    }
    if stat == Some("3")
        && matches!(
            *state.status,
            MeritzOrderLifecycleStatus::Open | MeritzOrderLifecycleStatus::Partial
        )
    {
        let after_fill = (quantity - filled).max(Decimal::ZERO);
        let auto_cancelled = (after_fill - state.children.cancelled).max(Decimal::ZERO);
        if let Some(sum) = state.children.cancelled.checked_add(auto_cancelled) {
            state.children.cancelled = sum;
        }
        // The ledger requires the cancel events to add up to the cancelled total.
        if auto_cancelled > Decimal::ZERO && !state.children.confirmed_cancels.is_empty() {
            state
                .children
                .confirmed_cancels
                .insert(MERITZ_US_AUTO_CANCEL_ID.to_owned(), auto_cancelled);
        }
        *state.status = MeritzOrderLifecycleStatus::Cancelled;
        *state.remaining = Some(Decimal::ZERO);
    }
}

pub(crate) fn record_parent<'a>(
    seen: &mut BTreeMap<(String, u64), &'a Map<String, Value>>,
    out: &mut Vec<EvaluatedMeritzOrder>,
    eval: EvaluatedMeritzOrder,
    row: &'a Map<String, Value>,
    err: &'static str,
) -> Result<(), String> {
    if let Some(prev) = seen.insert((eval.row.symbol.clone(), eval.order_no_u64), row) {
        return if prev == row {
            Ok(())
        } else {
            Err(err.to_owned())
        };
    }
    out.push(eval);
    Ok(())
}

pub(crate) fn parse_fill_price(
    row: &Map<String, Value>,
    filled: Decimal,
    field: &str,
    ccy: &Currency,
) -> Result<Option<Price>, String> {
    if filled > Decimal::ZERO {
        parse_optional_positive_price(row.get(field), ccy, field)
    } else {
        Ok(None)
    }
}

pub(crate) fn parse_side(raw: Option<&str>) -> Option<OrderSide> {
    match raw {
        Some("1") => Some(OrderSide::Sell),
        Some("2") => Some(OrderSide::Buy),
        _ => None,
    }
}

pub(crate) fn row_str<'a>(row: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    row.get(key).and_then(Value::as_str).map(str::trim)
}
