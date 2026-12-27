//! Conservation & monotonicity-verified [`ReconcileSnapshot`] construction for Meritz orders.
use std::collections::BTreeMap;

use qb_types::{time::UtcInstant, Observed};
use rust_decimal::Decimal;

use crate::{
    adapters::meritz::{
        parse::{
            currency_for_market, decimal_to_qty, normalize_input_symbol, parse_meritz_order_no_str,
        },
        read_orders::EvaluatedMeritzOrder,
        types::MeritzOrderLifecycleStatus,
    },
    core::{parse_strict_decimal, Market},
    order::{LedgerRecord, LedgerState},
    reconcile::{ReconcileSnapshot, ReconcileStatus, RecordedCancel},
};

pub(crate) struct MeritzSnapshotCtx<'a> {
    pub(crate) account_ref: &'a str,
    pub(crate) market: Market,
    pub(crate) expected_symbol: &'a str,
    pub(crate) record: &'a LedgerRecord,
    pub(crate) pages_fetched: usize,
    pub(crate) observed_at: UtcInstant,
}

/// Builds a conservation-, monotonicity-, and exact-`vendor_id`-verified [`ReconcileSnapshot`].
pub(crate) fn build_meritz_reconcile_snapshot(
    ctx: &MeritzSnapshotCtx<'_>,
    eval: &EvaluatedMeritzOrder,
) -> Observed<ReconcileSnapshot> {
    match build_snapshot_inner(ctx, eval) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn build_snapshot_inner(
    ctx: &MeritzSnapshotCtx<'_>,
    eval: &EvaluatedMeritzOrder,
) -> Result<ReconcileSnapshot, String> {
    if ctx.record.intent_key.account_id != ctx.account_ref {
        return Err("meritz_reconcile_account_mismatch".to_owned());
    }
    let Some(rec_sym) = normalize_input_symbol(ctx.market, &ctx.record.intent_key.instrument_id)
    else {
        return Err("meritz_reconcile_invalid_ledger_symbol".to_owned());
    };
    if rec_sym != ctx.expected_symbol || eval.row.symbol != ctx.expected_symbol {
        return Err("meritz_reconcile_symbol_mismatch".to_owned());
    }
    if ctx.record.order_currency != currency_for_market(ctx.market)? {
        return Err("meritz_reconcile_currency_mismatch".to_owned());
    }
    if eval.row.side != Some(ctx.record.intent_key.side) {
        return Err("meritz_reconcile_side_mismatch".to_owned());
    }
    let Some(prior_vendor) = prior_record_vendor_id(ctx.record) else {
        return Err("meritz_reconcile_unknown_order_missing_vendor_id".to_owned());
    };
    let Some((prior_no, _)) = parse_meritz_order_no_str(prior_vendor) else {
        return Err("meritz_reconcile_invalid_prior_vendor_id".to_owned());
    };
    if prior_no != eval.order_no_u64 {
        return Err("meritz_reconcile_order_id_mismatch".to_owned());
    }
    if matches!(
        eval.row.status,
        MeritzOrderLifecycleStatus::Unknown | MeritzOrderLifecycleStatus::Rejected
    ) {
        return Err("meritz_reconcile_order_status_unreconcilable".to_owned());
    }
    let Some(remaining) = eval.remaining else {
        return Err("meritz_reconcile_missing_remaining".to_owned());
    };
    let req_dec = ledger_qty(&ctx.record.requested_qty, "requested_qty")?;
    if eval.quantity <= Decimal::ZERO || eval.quantity > req_dec {
        return Err("meritz_reconcile_accepted_exceeds_requested".to_owned());
    }
    let filled = ledger_qty(&eval.row.filled, "filled")?;
    let cancelled = ledger_qty(&eval.row.cancelled, "cancelled")?;
    let accounted = filled
        .checked_add(cancelled)
        .and_then(|s| s.checked_add(remaining));
    if accounted != Some(eval.quantity) {
        return Err("meritz_reconcile_conservation_violation".to_owned());
    }
    verify_monotonicity(ctx.record, eval.quantity, remaining, filled, cancelled)?;
    let fills = ctx
        .record
        .reconciled
        .as_ref()
        .map(|s| s.fills.clone())
        .unwrap_or_default();
    let cancels = merge_cancel_records(ctx.record, &eval.confirmed_cancels, ctx.observed_at)?;
    let status = if remaining.is_zero() {
        ReconcileStatus::Closed
    } else {
        ReconcileStatus::Open
    };
    Ok(ReconcileSnapshot {
        account_id: ctx.account_ref.to_owned(),
        client_order_id: ctx.record.client_order_id.clone(),
        vendor_id: prior_vendor.to_owned(),
        accepted_qty: decimal_to_qty(eval.quantity, "accepted_qty")?,
        cumulative_filled: decimal_to_qty(filled, "cumulative_filled")?,
        confirmed_cancelled: decimal_to_qty(cancelled, "confirmed_cancelled")?,
        open_remaining: decimal_to_qty(remaining, "open_remaining")?,
        fills,
        cancels,
        status,
        pages_fetched: ctx.pages_fetched,
        last_observed_at: ctx.observed_at,
    })
}

fn verify_monotonicity(
    record: &LedgerRecord,
    accepted: Decimal,
    remaining: Decimal,
    filled: Decimal,
    cancelled: Decimal,
) -> Result<(), String> {
    let Some(prev) = &record.reconciled else {
        return Ok(());
    };
    if accepted != ledger_qty(&prev.accepted_qty, "prev_accepted")? {
        return Err("meritz_reconcile_accepted_qty_changed".to_owned());
    }
    if filled < ledger_qty(&prev.cumulative_filled, "prev_filled")? {
        return Err("meritz_reconcile_filled_qty_regressed".to_owned());
    }
    if cancelled < ledger_qty(&prev.confirmed_cancelled, "prev_cancelled")? {
        return Err("meritz_reconcile_cancelled_qty_regressed".to_owned());
    }
    if remaining > ledger_qty(&prev.open_remaining, "prev_remaining")? {
        return Err("meritz_reconcile_remaining_qty_increased".to_owned());
    }
    Ok(())
}

pub(super) fn ledger_qty(qty: &qb_types::Qty, label: &str) -> Result<Decimal, String> {
    parse_strict_decimal(&qty.value())
        .filter(|d| *d >= Decimal::ZERO)
        .ok_or_else(|| format!("meritz_reconcile_corrupt_{label}"))
}

fn merge_cancel_records(
    record: &LedgerRecord,
    confirmed_cancels: &BTreeMap<String, Decimal>,
    observed_at: UtcInstant,
) -> Result<BTreeMap<String, RecordedCancel>, String> {
    let mut cancels = record
        .reconciled
        .as_ref()
        .map(|s| s.cancels.clone())
        .unwrap_or_default();
    let ts = observed_at.utc().unix_timestamp();
    for (cancel_id, qty) in confirmed_cancels {
        if qty.is_zero() {
            continue;
        }
        let cancel_qty = decimal_to_qty(*qty, "cancel_qty")?;
        if let Some(existing) = cancels.get(cancel_id) {
            if existing.qty != cancel_qty {
                return Err("meritz_reconcile_conflicting_cancel_qty".to_owned());
            }
        } else {
            let sequence = u64::try_from(cancels.len())
                .map_err(|_| "meritz_reconcile_cancel_sequence_overflow".to_owned())?;
            cancels.insert(
                cancel_id.clone(),
                RecordedCancel {
                    cancel_id: cancel_id.clone(),
                    qty: cancel_qty,
                    sequence,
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
