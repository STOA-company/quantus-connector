//! Validate that fills and cancellations agree with prior ledger entries.
use std::{cmp::Ordering, collections::BTreeMap};

use qb_types::{Price, Qty};
use quantus_connector::{
    IntentKey, LedgerError, LedgerRecord, LedgerState, ReconcileSnapshot, ReconcileStatus,
    RecordedCancel, RecordedFill,
};
use rust_decimal::Decimal;

use super::rules::{exact_decimal_add, exact_decimal_cmp};

pub const ERR_RECONCILE_CONFLICT: &str = "reconcile_conflict";
pub const ERR_ACCOUNT_MISMATCH: &str = "account_mismatch";
pub const ERR_INVALID_STATE_TRANSITION: &str = "invalid_state_transition";
pub const ERR_INVALID_RECONCILE_SNAPSHOT: &str = "invalid_reconcile_snapshot";

pub(crate) fn is_clean_nonempty(value: &str) -> bool {
    let trimmed = value.trim();
    !trimmed.is_empty() && trimmed.len() == value.len() && !value.chars().any(char::is_control)
}

pub(crate) fn parse_qty_dec(qty: &Qty, label: &str) -> Result<Decimal, LedgerError> {
    Decimal::from_str_exact(&qty.value()).map_err(|_| LedgerError::new(label))
}

pub(crate) fn parse_price_dec(price: &Price, label: &str) -> Result<Decimal, LedgerError> {
    Decimal::from_str_exact(&price.amount()).map_err(|_| LedgerError::new(label))
}

pub(crate) fn validate_intent_key(key: &IntentKey) -> Result<(), LedgerError> {
    if !is_clean_nonempty(&key.round_id)
        || !is_clean_nonempty(&key.account_id)
        || !is_clean_nonempty(&key.strategy_run_id)
        || !is_clean_nonempty(&key.instrument_id)
    {
        return Err(LedgerError::new("invalid_intent_key"));
    }
    Ok(())
}

struct ParsedReconcileQty {
    accepted: Decimal,
    filled: Decimal,
    cancelled: Decimal,
    remaining: Decimal,
}

fn validate_snapshot_header(
    key: &IntentKey,
    snap: &ReconcileSnapshot,
) -> Result<ParsedReconcileQty, LedgerError> {
    validate_intent_key(key)?;
    if key.account_id != snap.account_id {
        return Err(LedgerError::new(ERR_ACCOUNT_MISMATCH));
    }
    if !is_clean_nonempty(&snap.client_order_id)
        || !is_clean_nonempty(&snap.vendor_id)
        || i64::try_from(snap.pages_fetched).is_err()
    {
        return Err(LedgerError::new(ERR_INVALID_RECONCILE_SNAPSHOT));
    }
    let accepted = parse_qty_dec(&snap.accepted_qty, ERR_INVALID_RECONCILE_SNAPSHOT)?;
    let filled = parse_qty_dec(&snap.cumulative_filled, ERR_INVALID_RECONCILE_SNAPSHOT)?;
    let cancelled = parse_qty_dec(&snap.confirmed_cancelled, ERR_INVALID_RECONCILE_SNAPSHOT)?;
    let remaining = parse_qty_dec(&snap.open_remaining, ERR_INVALID_RECONCILE_SNAPSHOT)?;
    if accepted <= Decimal::ZERO
        || filled < Decimal::ZERO
        || cancelled < Decimal::ZERO
        || remaining < Decimal::ZERO
    {
        return Err(LedgerError::new(ERR_INVALID_RECONCILE_SNAPSHOT));
    }
    Ok(ParsedReconcileQty {
        accepted,
        filled,
        cancelled,
        remaining,
    })
}

fn check_acceptance_match(
    record: &LedgerRecord,
    snap: &ReconcileSnapshot,
    snap_accepted: Decimal,
) -> Result<(), LedgerError> {
    match &record.state {
        LedgerState::NotSent { .. } | LedgerState::Rejected { .. } => {
            Err(LedgerError::new(ERR_INVALID_STATE_TRANSITION))
        }
        LedgerState::Accepted {
            vendor_id,
            accepted_qty,
            ..
        } => {
            let rec_accepted = parse_qty_dec(accepted_qty, ERR_RECONCILE_CONFLICT)?;
            if snap.vendor_id != *vendor_id || snap_accepted != rec_accepted {
                return Err(LedgerError::new(ERR_RECONCILE_CONFLICT));
            }
            Ok(())
        }
        LedgerState::Sending | LedgerState::Unknown { .. } => Ok(()),
    }
}

fn check_conservation(snap: &ReconcileSnapshot) -> Result<(), LedgerError> {
    let filled = snap.cumulative_filled.value();
    let cancelled = snap.confirmed_cancelled.value();
    let remaining = snap.open_remaining.value();
    let accepted = snap.accepted_qty.value();
    let accounted = exact_decimal_add(&filled, &cancelled)
        .and_then(|partial| exact_decimal_add(&partial, &remaining))
        .ok_or_else(|| LedgerError::new(ERR_RECONCILE_CONFLICT))?;
    if exact_decimal_cmp(&accounted, &accepted) != Some(Ordering::Equal) {
        return Err(LedgerError::new(ERR_RECONCILE_CONFLICT));
    }
    if snap.status == ReconcileStatus::Closed
        && exact_decimal_cmp(&remaining, "0") != Some(Ordering::Equal)
    {
        return Err(LedgerError::new(ERR_RECONCILE_CONFLICT));
    }
    Ok(())
}

fn check_prior_monotonicity(
    prev: &ReconcileSnapshot,
    snap: &ReconcileSnapshot,
    qty: &ParsedReconcileQty,
) -> Result<(), LedgerError> {
    let prev_accepted = parse_qty_dec(&prev.accepted_qty, ERR_RECONCILE_CONFLICT)?;
    let prev_filled = parse_qty_dec(&prev.cumulative_filled, ERR_RECONCILE_CONFLICT)?;
    let prev_cancelled = parse_qty_dec(&prev.confirmed_cancelled, ERR_RECONCILE_CONFLICT)?;
    let prev_remaining = parse_qty_dec(&prev.open_remaining, ERR_RECONCILE_CONFLICT)?;
    let closed_reopened =
        prev.status == ReconcileStatus::Closed && snap.status != ReconcileStatus::Closed;
    if prev.last_observed_at.utc() > snap.last_observed_at.utc()
        || closed_reopened
        || qty.filled < prev_filled
        || qty.cancelled < prev_cancelled
        || qty.remaining > prev_remaining
        || prev.vendor_id != snap.vendor_id
        || qty.accepted != prev_accepted
    {
        return Err(LedgerError::new(ERR_RECONCILE_CONFLICT));
    }
    Ok(())
}

fn fills_equal_pg(left: &RecordedFill, right: &RecordedFill) -> Result<bool, LedgerError> {
    let l_qty = parse_qty_dec(&left.qty, ERR_RECONCILE_CONFLICT)?;
    let r_qty = parse_qty_dec(&right.qty, ERR_RECONCILE_CONFLICT)?;
    let l_price = parse_price_dec(&left.price, ERR_RECONCILE_CONFLICT)?;
    let r_price = parse_price_dec(&right.price, ERR_RECONCILE_CONFLICT)?;
    Ok(left.execution_id == right.execution_id
        && l_qty == r_qty
        && l_price == r_price
        && left.price.currency() == right.price.currency()
        && left.sequence == right.sequence
        && left.occurred_at_unix_secs == right.occurred_at_unix_secs)
}

fn cancels_equal_pg(left: &RecordedCancel, right: &RecordedCancel) -> Result<bool, LedgerError> {
    let l_qty = parse_qty_dec(&left.qty, ERR_RECONCILE_CONFLICT)?;
    let r_qty = parse_qty_dec(&right.qty, ERR_RECONCILE_CONFLICT)?;
    Ok(left.cancel_id == right.cancel_id
        && l_qty == r_qty
        && left.sequence == right.sequence
        && left.occurred_at_unix_secs == right.occurred_at_unix_secs)
}

fn merge_fills(
    prev: Option<&ReconcileSnapshot>,
    snap: &ReconcileSnapshot,
) -> Result<BTreeMap<String, RecordedFill>, LedgerError> {
    let mut merged = prev.map(|p| p.fills.clone()).unwrap_or_default();
    for (id, fill) in &snap.fills {
        if id != &fill.execution_id
            || !is_clean_nonempty(&fill.execution_id)
            || !is_clean_nonempty(fill.price.currency().as_str())
            || i64::try_from(fill.sequence).is_err()
        {
            return Err(LedgerError::new("invalid_reconcile_fill"));
        }
        let qty_dec = parse_qty_dec(&fill.qty, "invalid_reconcile_fill")?;
        let price_dec = parse_price_dec(&fill.price, "invalid_reconcile_fill")?;
        if qty_dec <= Decimal::ZERO || price_dec < Decimal::ZERO {
            return Err(LedgerError::new("invalid_reconcile_fill"));
        }
        if let Some(existing) = merged.get(id) {
            if !fills_equal_pg(existing, fill)? {
                return Err(LedgerError::new(ERR_RECONCILE_CONFLICT));
            }
        } else {
            merged.insert(id.clone(), fill.clone());
        }
    }
    if !merged.is_empty() {
        let mut sum = "0".to_owned();
        for fill in merged.values() {
            let qty_str = fill.qty.value();
            sum = exact_decimal_add(&sum, &qty_str)
                .ok_or_else(|| LedgerError::new(ERR_RECONCILE_CONFLICT))?;
        }
        let expected = snap.cumulative_filled.value();
        if exact_decimal_cmp(&sum, &expected) != Some(Ordering::Equal) {
            return Err(LedgerError::new(ERR_RECONCILE_CONFLICT));
        }
    }
    Ok(merged)
}

fn merge_cancels(
    prev: Option<&ReconcileSnapshot>,
    snap: &ReconcileSnapshot,
) -> Result<BTreeMap<String, RecordedCancel>, LedgerError> {
    let mut merged = prev.map(|p| p.cancels.clone()).unwrap_or_default();
    for (id, cancel) in &snap.cancels {
        if id != &cancel.cancel_id
            || !is_clean_nonempty(&cancel.cancel_id)
            || i64::try_from(cancel.sequence).is_err()
        {
            return Err(LedgerError::new("invalid_reconcile_cancel"));
        }
        let qty_dec = parse_qty_dec(&cancel.qty, "invalid_reconcile_cancel")?;
        if qty_dec <= Decimal::ZERO {
            return Err(LedgerError::new("invalid_reconcile_cancel"));
        }
        if let Some(existing) = merged.get(id) {
            if !cancels_equal_pg(existing, cancel)? {
                return Err(LedgerError::new(ERR_RECONCILE_CONFLICT));
            }
        } else {
            merged.insert(id.clone(), cancel.clone());
        }
    }
    if !merged.is_empty() {
        let mut sum = "0".to_owned();
        for cancel in merged.values() {
            let qty_str = cancel.qty.value();
            sum = exact_decimal_add(&sum, &qty_str)
                .ok_or_else(|| LedgerError::new(ERR_RECONCILE_CONFLICT))?;
        }
        let expected = snap.confirmed_cancelled.value();
        if exact_decimal_cmp(&sum, &expected) != Some(Ordering::Equal) {
            return Err(LedgerError::new(ERR_RECONCILE_CONFLICT));
        }
    }
    Ok(merged)
}

pub(crate) fn build_validated_reconcile(
    record: &LedgerRecord,
    key: &IntentKey,
    snap: &ReconcileSnapshot,
) -> Result<ReconcileSnapshot, LedgerError> {
    let qty = validate_snapshot_header(key, snap)?;
    if record.intent_key.account_id != snap.account_id
        || record.client_order_id != snap.client_order_id
    {
        return Err(LedgerError::new(ERR_ACCOUNT_MISMATCH));
    }
    check_acceptance_match(record, snap, qty.accepted)?;
    check_conservation(snap)?;
    if let Some(prev) = &record.reconciled {
        check_prior_monotonicity(prev, snap, &qty)?;
    }
    let merged_fills = merge_fills(record.reconciled.as_ref(), snap)?;
    let merged_cancels = merge_cancels(record.reconciled.as_ref(), snap)?;
    Ok(ReconcileSnapshot {
        fills: merged_fills,
        cancels: merged_cancels,
        ..snap.clone()
    })
}
