//! Conservation & monotonicity-verified [`ReconcileSnapshot`] construction for DBFI orders.
use std::collections::BTreeMap;

use qb_types::{time::UtcInstant, Observed};
use rust_decimal::Decimal;

use crate::{
    adapters::dbfi::{
        read_parse::{currency_for_market, normalize_input_symbol, u64_to_qty},
        reconcile_eval::EvaluatedDbfiReconcile,
    },
    core::{parse_strict_decimal, Market},
    order::{LedgerRecord, LedgerState},
    reconcile::{ReconcileSnapshot, ReconcileStatus, RecordedCancel},
};

pub(crate) struct DbfiSnapshotCtx<'a> {
    pub(crate) account_ref: &'a str,
    pub(crate) market: Market,
    pub(crate) expected_symbol: &'a str,
    pub(crate) record: &'a LedgerRecord,
    pub(crate) pages_fetched: usize,
    pub(crate) observed_at: UtcInstant,
}

/// Builds a conservation- and monotonicity-verified [`ReconcileSnapshot`] against `LedgerRecord`.
pub(crate) fn build_dbfi_reconcile_snapshot(
    ctx: &DbfiSnapshotCtx<'_>,
    eval: &EvaluatedDbfiReconcile,
) -> Observed<ReconcileSnapshot> {
    match build_snapshot_inner(ctx, eval) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn build_snapshot_inner(
    ctx: &DbfiSnapshotCtx<'_>,
    eval: &EvaluatedDbfiReconcile,
) -> Result<ReconcileSnapshot, String> {
    if ctx.record.intent_key.account_id != ctx.account_ref {
        return Err("dbfi_reconcile_account_mismatch".to_owned());
    }
    let Some(rec_sym) = normalize_input_symbol(ctx.market, &ctx.record.intent_key.instrument_id)
    else {
        return Err("dbfi_reconcile_invalid_ledger_symbol".to_owned());
    };
    if rec_sym != ctx.expected_symbol || eval.symbol != ctx.expected_symbol {
        return Err("dbfi_reconcile_symbol_mismatch".to_owned());
    }
    if ctx.record.order_currency != currency_for_market(ctx.market)? {
        return Err("dbfi_reconcile_currency_mismatch".to_owned());
    }
    if let Some(prior_vendor) = prior_record_vendor_id(ctx.record) {
        if prior_vendor != eval.order_id {
            return Err("dbfi_reconcile_order_id_mismatch".to_owned());
        }
    }
    match eval.side {
        Some(side) if side != ctx.record.intent_key.side => {
            return Err("dbfi_reconcile_side_mismatch".to_owned());
        }
        None if prior_record_vendor_id(ctx.record).is_none() => {
            return Err("dbfi_reconcile_side_unproven".to_owned());
        }
        Some(_) | None => {}
    }
    let req_dec = parse_strict_decimal(&ctx.record.requested_qty.value())
        .filter(|d| *d > Decimal::ZERO && d.fract().is_zero())
        .ok_or_else(|| "dbfi_reconcile_corrupt_requested_qty".to_owned())?;
    let acc_dec = Decimal::from(eval.accepted_qty);
    if acc_dec > req_dec {
        return Err("dbfi_reconcile_accepted_exceeds_requested".to_owned());
    }
    let accounted = eval
        .filled
        .checked_add(eval.cancelled)
        .and_then(|s| s.checked_add(eval.remaining));
    if accounted != Some(eval.accepted_qty) {
        return Err("dbfi_reconcile_conservation_violation".to_owned());
    }
    verify_monotonicity(ctx.record, eval)?;
    let fills = ctx
        .record
        .reconciled
        .as_ref()
        .map(|s| s.fills.clone())
        .unwrap_or_default();
    let cancels = merge_cancel_records(ctx.record, &eval.confirmed_cancels, ctx.observed_at)?;
    let status = if eval.remaining == 0 {
        ReconcileStatus::Closed
    } else {
        ReconcileStatus::Open
    };
    Ok(ReconcileSnapshot {
        account_id: ctx.account_ref.to_owned(),
        client_order_id: ctx.record.client_order_id.clone(),
        vendor_id: eval.order_id.clone(),
        accepted_qty: u64_to_qty(eval.accepted_qty, "accepted_qty")?,
        cumulative_filled: u64_to_qty(eval.filled, "cumulative_filled")?,
        confirmed_cancelled: u64_to_qty(eval.cancelled, "confirmed_cancelled")?,
        open_remaining: u64_to_qty(eval.remaining, "open_remaining")?,
        fills,
        cancels,
        status,
        pages_fetched: ctx.pages_fetched,
        last_observed_at: ctx.observed_at,
    })
}

fn verify_monotonicity(record: &LedgerRecord, eval: &EvaluatedDbfiReconcile) -> Result<(), String> {
    let Some(prev) = &record.reconciled else {
        return Ok(());
    };
    let prev_acc = parse_whole_ledger_qty(&prev.accepted_qty.value(), "prev_accepted")?;
    let prev_filled = parse_whole_ledger_qty(&prev.cumulative_filled.value(), "prev_filled")?;
    let prev_cancelled =
        parse_whole_ledger_qty(&prev.confirmed_cancelled.value(), "prev_cancelled")?;
    let prev_rem = parse_whole_ledger_qty(&prev.open_remaining.value(), "prev_remaining")?;
    if eval.accepted_qty != prev_acc {
        return Err("dbfi_reconcile_accepted_qty_changed".to_owned());
    }
    if eval.filled < prev_filled {
        return Err("dbfi_reconcile_filled_qty_regressed".to_owned());
    }
    if eval.cancelled < prev_cancelled {
        return Err("dbfi_reconcile_cancelled_qty_regressed".to_owned());
    }
    if eval.remaining > prev_rem {
        return Err("dbfi_reconcile_remaining_qty_increased".to_owned());
    }
    Ok(())
}

fn parse_whole_ledger_qty(text: &str, label: &str) -> Result<u64, String> {
    let dec = parse_strict_decimal(text)
        .filter(|d| *d >= Decimal::ZERO && d.fract().is_zero())
        .ok_or_else(|| format!("dbfi_reconcile_corrupt_{label}"))?;
    u64::try_from(dec).map_err(|_| format!("dbfi_reconcile_overflow_{label}"))
}

/// Ids made from the cumulative cancelled quantity because the broker sent no cancel row.
fn is_running_total_cancel_id(cancel_id: &str) -> bool {
    cancel_id.starts_with("us-cancel-") || cancel_id.starts_with("kr-cancel-")
}

fn recorded_cancel_total(cancels: &BTreeMap<String, RecordedCancel>) -> Result<u64, String> {
    cancels.values().try_fold(0_u64, |sum, cancel| {
        sum.checked_add(parse_whole_ledger_qty(&cancel.qty.value(), "prior_cancel")?)
            .ok_or_else(|| "dbfi_reconcile_cancel_overflow".to_owned())
    })
}

fn merge_cancel_records(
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
    for (idx, (cancel_id, reported)) in confirmed_cancels.iter().enumerate() {
        let qty = if is_running_total_cancel_id(cancel_id) {
            if cancels.contains_key(cancel_id) {
                continue;
            }
            // The row reports a running total, so only the part not yet recorded is a new event.
            let new_part = reported
                .checked_sub(recorded_cancel_total(&cancels)?)
                .ok_or_else(|| "dbfi_reconcile_cancelled_qty_regressed".to_owned())?;
            if new_part == 0 {
                continue;
            }
            new_part
        } else {
            *reported
        };
        let cancel_qty = u64_to_qty(qty, "cancel_qty")?;
        if let Some(existing) = cancels.get(cancel_id) {
            if existing.qty != cancel_qty {
                return Err("dbfi_reconcile_conflicting_cancel_qty".to_owned());
            }
        } else {
            cancels.insert(
                cancel_id.clone(),
                RecordedCancel {
                    cancel_id: cancel_id.clone(),
                    qty: cancel_qty,
                    sequence: u64::try_from(idx).unwrap_or(0),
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
