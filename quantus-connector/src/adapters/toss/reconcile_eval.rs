//! Pure exact-Decimal conservation evaluator for Toss order reconciliation.
use std::collections::BTreeMap;

use qb_types::Qty;
use rust_decimal::Decimal;

use crate::{
    adapters::toss::types::{format_toss_decimal, TossOrderSnapshot, TossOrderStatus},
    core::parse_strict_decimal,
    order::{LedgerRecord, LedgerState},
    reconcile::{ReconcileSnapshot, ReconcileStatus, RecordedCancel},
};

pub(crate) fn evaluate_toss_reconcile(
    account_id: &str,
    record: &LedgerRecord,
    order: &TossOrderSnapshot,
) -> Result<ReconcileSnapshot, String> {
    if order.order_amount.is_some() {
        return Err("toss_reconcile_amount_order_qty_unverified".to_owned());
    }
    let requested_qty = parse_strict_decimal(&record.requested_qty.value())
        .filter(|val| *val > Decimal::ZERO)
        .ok_or_else(|| "toss_reconcile_amount_or_unfixed_requested_qty".to_owned())?;
    let accepted = order
        .quantity
        .filter(|val| *val > Decimal::ZERO)
        .ok_or_else(|| "toss_reconcile_missing_order_quantity".to_owned())?;
    if accepted > requested_qty {
        return Err("toss_reconcile_quantity_exceeds_requested".to_owned());
    }
    if let Some(prev) = &record.reconciled {
        let prev_accepted = parse_strict_decimal(&prev.accepted_qty.value())
            .ok_or_else(|| "toss_reconcile_corrupt_prior_accepted_qty".to_owned())?;
        if accepted != prev_accepted {
            return Err("toss_reconcile_accepted_qty_mismatch".to_owned());
        }
        let prev_filled = parse_strict_decimal(&prev.cumulative_filled.value())
            .ok_or_else(|| "toss_reconcile_corrupt_prior_cumulative_filled".to_owned())?;
        if order.filled < prev_filled {
            return Err("toss_reconcile_cumulative_filled_regressed".to_owned());
        }
    }
    if order.filled < Decimal::ZERO || order.filled > accepted {
        return Err("toss_reconcile_overfill".to_owned());
    }
    let (open_remaining, confirmed_cancelled, status) = classify_reconcile_state(order, accepted)?;
    if let Some(wire_rem) = order.remaining {
        if wire_rem != open_remaining {
            return Err("toss_reconcile_remaining_mismatch".to_owned());
        }
    }
    let accounted = order
        .filled
        .checked_add(confirmed_cancelled)
        .and_then(|sum| sum.checked_add(open_remaining))
        .ok_or_else(|| "toss_reconcile_qty_overflow".to_owned())?;
    if accounted != accepted {
        return Err("toss_reconcile_conservation_mismatch".to_owned());
    }
    let fills = record
        .reconciled
        .as_ref()
        .map(|snap| snap.fills.clone())
        .unwrap_or_default();
    let cancels = build_cancel_map(record, order, confirmed_cancelled)?;
    Ok(ReconcileSnapshot {
        account_id: account_id.to_owned(),
        client_order_id: record.client_order_id.clone(),
        vendor_id: order.order_id.clone(),
        accepted_qty: decimal_to_qty(accepted, "accepted_qty")?,
        cumulative_filled: decimal_to_qty(order.filled, "cumulative_filled")?,
        confirmed_cancelled: decimal_to_qty(confirmed_cancelled, "confirmed_cancelled")?,
        open_remaining: decimal_to_qty(open_remaining, "open_remaining")?,
        fills,
        cancels,
        status,
        pages_fetched: 1,
        last_observed_at: order.observed_at,
    })
}

pub(crate) fn prior_record_vendor_id(record: &LedgerRecord) -> Option<&str> {
    if let Some(snap) = &record.reconciled {
        return Some(snap.vendor_id.as_str());
    }
    match &record.state {
        LedgerState::Accepted { vendor_id, .. } => Some(vendor_id.as_str()),
        LedgerState::Sending
        | LedgerState::NotSent { .. }
        | LedgerState::Rejected { .. }
        | LedgerState::Unknown { .. } => None,
    }
}

fn classify_reconcile_state(
    order: &TossOrderSnapshot,
    accepted: Decimal,
) -> Result<(Decimal, Decimal, ReconcileStatus), String> {
    match order.status {
        TossOrderStatus::Open => {
            if order.cancelled.is_some_and(|c| c > Decimal::ZERO) {
                return Err("toss_reconcile_open_order_has_cancelled".to_owned());
            }
            let remaining = accepted
                .checked_sub(order.filled)
                .ok_or_else(|| "toss_reconcile_qty_underflow".to_owned())?;
            if remaining <= Decimal::ZERO {
                return Err("toss_reconcile_open_zero_remaining".to_owned());
            }
            Ok((remaining, Decimal::ZERO, ReconcileStatus::Open))
        }
        TossOrderStatus::Partial => {
            if order.filled <= Decimal::ZERO {
                return Err("toss_reconcile_partial_zero_fills".to_owned());
            }
            if order.cancelled.is_some_and(|c| c > Decimal::ZERO) {
                return Err("toss_reconcile_partial_order_has_cancelled".to_owned());
            }
            let remaining = accepted
                .checked_sub(order.filled)
                .ok_or_else(|| "toss_reconcile_qty_underflow".to_owned())?;
            if remaining <= Decimal::ZERO {
                return Err("toss_reconcile_partial_zero_remaining".to_owned());
            }
            Ok((remaining, Decimal::ZERO, ReconcileStatus::Open))
        }
        TossOrderStatus::Filled => {
            if order.filled != accepted {
                return Err("toss_reconcile_filled_qty_mismatch".to_owned());
            }
            if order.cancelled.is_some_and(|c| c > Decimal::ZERO) {
                return Err("toss_reconcile_filled_order_has_cancelled".to_owned());
            }
            Ok((Decimal::ZERO, Decimal::ZERO, ReconcileStatus::Closed))
        }
        TossOrderStatus::Cancelled => {
            let expected = accepted
                .checked_sub(order.filled)
                .ok_or_else(|| "toss_reconcile_qty_underflow".to_owned())?;
            if let Some(wire_c) = order.cancelled {
                if wire_c != expected {
                    return Err("toss_reconcile_cancelled_qty_mismatch".to_owned());
                }
            }
            Ok((Decimal::ZERO, expected, ReconcileStatus::Closed))
        }
        TossOrderStatus::Rejected => {
            if !order.filled.is_zero() {
                return Err("toss_reconcile_rejected_order_has_fills".to_owned());
            }
            if let Some(wire_c) = order.cancelled {
                if wire_c != accepted {
                    return Err("toss_reconcile_rejected_cancelled_mismatch".to_owned());
                }
            }
            Ok((Decimal::ZERO, accepted, ReconcileStatus::Closed))
        }
        TossOrderStatus::Unknown => Err("toss_reconcile_unknown_order_status".to_owned()),
    }
}

fn build_cancel_map(
    record: &LedgerRecord,
    order: &TossOrderSnapshot,
    confirmed_cancelled: Decimal,
) -> Result<BTreeMap<String, RecordedCancel>, String> {
    let mut cancels = record
        .reconciled
        .as_ref()
        .map(|snap| snap.cancels.clone())
        .unwrap_or_default();
    if confirmed_cancelled.is_zero() {
        if !cancels.is_empty() {
            return Err("toss_reconcile_unexpected_prior_cancel".to_owned());
        }
        return Ok(cancels);
    }
    let cancel_id = format!("toss-cancel-{}", order.order_id);
    let qty = decimal_to_qty(confirmed_cancelled, "confirmed_cancelled")?;
    if !cancels
        .get(&cancel_id)
        .is_some_and(|existing| existing.qty == qty)
    {
        cancels.insert(
            cancel_id.clone(),
            RecordedCancel {
                cancel_id,
                qty,
                sequence: 0,
                occurred_at_unix_secs: order.observed_at.utc().unix_timestamp(),
            },
        );
    }
    Ok(cancels)
}

fn decimal_to_qty(value: Decimal, label: &str) -> Result<Qty, String> {
    Qty::parse(&format_toss_decimal(value)).map_err(|_| format!("toss_reconcile_invalid_{label}"))
}
