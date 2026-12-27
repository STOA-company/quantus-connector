//! Conservation-verified [`ReconcileSnapshot`] construction against persisted [`LedgerRecord`].
use std::collections::BTreeMap;

use qb_types::{time::UtcInstant, Observed};
use rust_decimal::Decimal;

use crate::{
    adapters::kiwoom::{
        parse::{currency_for_market, normalize_input_symbol, u64_to_qty},
        reconcile_eval::EvaluatedKiwoomOrder,
        types::KiwoomOrderLifecycleStatus,
    },
    core::{parse_strict_decimal, Market},
    order::{LedgerRecord, LedgerState},
    reconcile::{ReconcileSnapshot, ReconcileStatus, RecordedCancel},
};

/// Builds a conservation-verified [`ReconcileSnapshot`] against the persisted [`LedgerRecord`].
pub(crate) fn build_reconcile_snapshot(
    account_ref: &str,
    market: Market,
    expected_symbol: &str,
    record: &LedgerRecord,
    evaluated: &EvaluatedKiwoomOrder,
    pages_fetched: usize,
    observed_at: UtcInstant,
) -> Observed<ReconcileSnapshot> {
    match build_reconcile_snapshot_inner(
        account_ref,
        market,
        expected_symbol,
        record,
        evaluated,
        pages_fetched,
        observed_at,
    ) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn build_reconcile_snapshot_inner(
    account_ref: &str,
    market: Market,
    expected_symbol: &str,
    record: &LedgerRecord,
    evaluated: &EvaluatedKiwoomOrder,
    pages_fetched: usize,
    observed_at: UtcInstant,
) -> Result<ReconcileSnapshot, String> {
    if record.intent_key.account_id != account_ref {
        return Err("kiwoom_reconcile_account_mismatch".to_owned());
    }
    let Some(record_sym) = normalize_input_symbol(market, &record.intent_key.instrument_id) else {
        return Err("kiwoom_reconcile_invalid_ledger_symbol".to_owned());
    };
    if record_sym != expected_symbol || evaluated.row.symbol != expected_symbol {
        return Err("kiwoom_reconcile_symbol_mismatch".to_owned());
    }
    let expected_ccy = currency_for_market(market)?;
    if record.order_currency != expected_ccy {
        return Err("kiwoom_reconcile_currency_mismatch".to_owned());
    }
    if let Some(prior_vendor) = prior_record_vendor_id(record) {
        if prior_vendor != evaluated.row.order_id {
            return Err("kiwoom_reconcile_order_id_mismatch".to_owned());
        }
    }
    match evaluated.row.side {
        Some(side) if side != record.intent_key.side => {
            return Err("kiwoom_reconcile_side_mismatch".to_owned());
        }
        None if prior_record_vendor_id(record).is_none() => {
            return Err("kiwoom_reconcile_side_unproven".to_owned());
        }
        Some(_) | None => {}
    }
    if evaluated.row.status == KiwoomOrderLifecycleStatus::Unknown {
        return Err("kiwoom_reconcile_order_status_unknown".to_owned());
    }
    let requested_dec = parse_strict_decimal(&record.requested_qty.value())
        .filter(|d| *d > Decimal::ZERO && d.fract().is_zero())
        .ok_or_else(|| "kiwoom_reconcile_corrupt_ledger_requested_qty".to_owned())?;
    let accepted_dec = Decimal::from(evaluated.quantity);
    if evaluated.quantity == 0 || accepted_dec > requested_dec {
        return Err("kiwoom_reconcile_qty_exceeds_requested".to_owned());
    }
    if let Some(prev) = &record.reconciled {
        let prev_acc = parse_strict_decimal(&prev.accepted_qty.value())
            .ok_or_else(|| "kiwoom_reconcile_corrupt_prev_accepted".to_owned())?;
        if accepted_dec != prev_acc {
            return Err("kiwoom_reconcile_accepted_qty_changed".to_owned());
        }
    }
    let accounted = evaluated
        .filled
        .checked_add(evaluated.cancelled)
        .and_then(|s| s.checked_add(evaluated.remaining));
    if accounted != Some(evaluated.quantity) {
        return Err("kiwoom_reconcile_conservation_violation".to_owned());
    }
    let fills = record
        .reconciled
        .as_ref()
        .map(|s| s.fills.clone())
        .unwrap_or_default();
    let cancels = build_cancel_records(record, &evaluated.confirmed_cancels, observed_at)?;
    let status = if evaluated.remaining == 0 {
        ReconcileStatus::Closed
    } else {
        ReconcileStatus::Open
    };
    Ok(ReconcileSnapshot {
        account_id: account_ref.to_owned(),
        client_order_id: record.client_order_id.clone(),
        vendor_id: evaluated.row.order_id.clone(),
        accepted_qty: u64_to_qty(evaluated.quantity, "accepted_qty")?,
        cumulative_filled: u64_to_qty(evaluated.filled, "cumulative_filled")?,
        confirmed_cancelled: u64_to_qty(evaluated.cancelled, "confirmed_cancelled")?,
        open_remaining: u64_to_qty(evaluated.remaining, "open_remaining")?,
        fills,
        cancels,
        status,
        pages_fetched,
        last_observed_at: observed_at,
    })
}

fn build_cancel_records(
    record: &LedgerRecord,
    confirmed_cancels: &[(String, u64)],
    observed_at: UtcInstant,
) -> Result<BTreeMap<String, RecordedCancel>, String> {
    let mut cancels = record
        .reconciled
        .as_ref()
        .map(|s| s.cancels.clone())
        .unwrap_or_default();
    let ts = observed_at.utc().unix_timestamp();
    for (idx, (cancel_no, qty)) in confirmed_cancels.iter().enumerate() {
        let cancel_qty = u64_to_qty(*qty, "cancel_qty")?;
        if let Some(existing) = cancels.get(cancel_no) {
            if existing.qty != cancel_qty {
                return Err("kiwoom_reconcile_conflicting_cancel_qty".to_owned());
            }
        } else {
            let seq = u64::try_from(idx).unwrap_or(0);
            cancels.insert(
                cancel_no.clone(),
                RecordedCancel {
                    cancel_id: cancel_no.clone(),
                    qty: cancel_qty,
                    sequence: seq,
                    occurred_at_unix_secs: ts,
                },
            );
        }
    }
    Ok(cancels)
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
