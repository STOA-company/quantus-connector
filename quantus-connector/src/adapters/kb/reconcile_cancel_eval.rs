//! Broker-confirmed cancellation events stored on the parent order.
use std::collections::BTreeMap;

use qb_types::time::UtcInstant;

use crate::{
    adapters::kb::{
        parse::u64_to_qty, read_orders_cancel::KbConfirmedCancel, reconcile::parse_nonneg_qty_u64,
    },
    order::LedgerRecord,
    reconcile::RecordedCancel,
};

/// Merges broker-confirmed cancel rows into prior `RecordedCancel` events while preserving
/// existing timestamps/sequences and enforcing exact sum and monotonicity.
pub(crate) fn build_order_cancel_events(
    record: &LedgerRecord,
    confirmed_cancels: &[KbConfirmedCancel],
    expected_cancelled: u64,
    observed_at: UtcInstant,
) -> Result<BTreeMap<String, RecordedCancel>, String> {
    let mut merged = record
        .reconciled
        .as_ref()
        .map(|s| s.cancels.clone())
        .unwrap_or_default();
    let broker_by_id: BTreeMap<&str, u64> = confirmed_cancels
        .iter()
        .map(|c| (c.cancel_order_id.as_str(), c.quantity))
        .collect();
    for (prev_id, prev_cancel) in &merged {
        let prev_qty = parse_nonneg_qty_u64(&prev_cancel.qty, "kb_reconcile_corrupt_prev")?;
        if broker_by_id.get(prev_id.as_str()).copied() != Some(prev_qty) {
            return Err("kb_reconcile_monotonicity_violation".to_owned());
        }
    }
    let mut next_seq = merged.values().map(|c| c.sequence).max().unwrap_or(0);
    for child in confirmed_cancels {
        if merged.contains_key(&child.cancel_order_id) {
            continue;
        }
        next_seq = next_seq
            .checked_add(1)
            .ok_or_else(|| "kb_reconcile_sequence_overflow".to_owned())?;
        merged.insert(
            child.cancel_order_id.clone(),
            RecordedCancel {
                cancel_id: child.cancel_order_id.clone(),
                qty: u64_to_qty(child.quantity, "kb_reconcile_cancel_qty")?,
                sequence: next_seq,
                occurred_at_unix_secs: observed_at.utc().unix_timestamp(),
            },
        );
    }
    if !merged.is_empty() {
        let mut sum: u64 = 0;
        for cancel in merged.values() {
            let q = parse_nonneg_qty_u64(&cancel.qty, "kb_reconcile_cancel_qty")?;
            sum = sum
                .checked_add(q)
                .ok_or_else(|| "kb_reconcile_conservation_violation".to_owned())?;
        }
        if sum != expected_cancelled {
            return Err("kb_reconcile_cancel_sum_mismatch".to_owned());
        }
    }
    Ok(merged)
}
