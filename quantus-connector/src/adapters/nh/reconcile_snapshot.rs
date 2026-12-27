//! PG16-invariant [`ReconcileSnapshot`] construction for NH original orders.
use qb_types::{time::UtcInstant, Observed};
use rust_decimal::Decimal;

use crate::{
    adapters::nh::{
        order_ledger::is_nh_cancel_record,
        read_parse::{currency_for_market, normalize_input_symbol, u64_to_qty},
        reconcile_eval::EvaluatedNhReconcile,
    },
    core::{parse_strict_decimal, Market},
    order::{LedgerRecord, LedgerState},
    reconcile::{ReconcileSnapshot, ReconcileStatus},
};

pub(crate) struct NhSnapshotCtx<'a> {
    pub(crate) account_ref: &'a str,
    pub(crate) market: Market,
    pub(crate) expected_symbol: &'a str,
    pub(crate) record: &'a LedgerRecord,
    pub(crate) pages_fetched: usize,
    pub(crate) observed_at: UtcInstant,
}

/// Builds a conservation-, monotonicity-, and `vendor_id`-verified [`ReconcileSnapshot`].
pub(crate) fn build_nh_reconcile_snapshot(
    ctx: &NhSnapshotCtx<'_>,
    eval: &EvaluatedNhReconcile,
) -> Observed<ReconcileSnapshot> {
    match build_snapshot_inner(ctx, eval) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn build_snapshot_inner(
    ctx: &NhSnapshotCtx<'_>,
    eval: &EvaluatedNhReconcile,
) -> Result<ReconcileSnapshot, String> {
    if ctx.record.intent_key.account_id != ctx.account_ref {
        return Err("nh_reconcile_account_mismatch".to_owned());
    }
    let Some(rec_sym) = normalize_input_symbol(ctx.market, &ctx.record.intent_key.instrument_id)
    else {
        return Err("nh_reconcile_invalid_ledger_symbol".to_owned());
    };
    if rec_sym != ctx.expected_symbol || eval.symbol != ctx.expected_symbol {
        return Err("nh_reconcile_symbol_mismatch".to_owned());
    }
    if ctx.record.order_currency != currency_for_market(ctx.market)? {
        return Err("nh_reconcile_currency_mismatch".to_owned());
    }
    verify_ledger_acceptance_match(ctx.record, eval)?;
    let req_dec = parse_strict_decimal(&ctx.record.requested_qty.value())
        .filter(|d| *d > Decimal::ZERO && d.fract().is_zero())
        .ok_or_else(|| "nh_reconcile_corrupt_requested_qty".to_owned())?;
    if eval.accepted_qty == 0 || Decimal::from(eval.accepted_qty) > req_dec {
        return Err("nh_reconcile_accepted_qty_out_of_bounds".to_owned());
    }
    let accounted = eval
        .filled
        .checked_add(eval.cancelled)
        .and_then(|sum| sum.checked_add(eval.remaining));
    if accounted != Some(eval.accepted_qty) {
        return Err("nh_reconcile_conservation_violation".to_owned());
    }
    let status = if eval.remaining == 0 {
        ReconcileStatus::Closed
    } else {
        ReconcileStatus::Open
    };
    verify_prior_monotonicity(ctx.record, eval, status, ctx.observed_at)?;
    let fills = ctx
        .record
        .reconciled
        .as_ref()
        .map(|s| s.fills.clone())
        .unwrap_or_default();
    let cancels = ctx
        .record
        .reconciled
        .as_ref()
        .map(|s| s.cancels.clone())
        .unwrap_or_default();
    Ok(ReconcileSnapshot {
        account_id: ctx.account_ref.to_owned(),
        client_order_id: ctx.record.client_order_id.clone(),
        vendor_id: eval.vendor_id.clone(),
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

fn verify_ledger_acceptance_match(
    record: &LedgerRecord,
    eval: &EvaluatedNhReconcile,
) -> Result<(), String> {
    if is_nh_cancel_record(record) {
        return Err("nh_reconcile_cancel_record_forbidden".to_owned());
    }
    match &record.state {
        LedgerState::NotSent { .. } | LedgerState::Rejected { .. } => {
            Err("nh_reconcile_non_reconcilable_state".to_owned())
        }
        LedgerState::Accepted {
            vendor_id,
            accepted_qty,
            ..
        } => {
            if vendor_id != &eval.vendor_id {
                return Err("nh_reconcile_vendor_id_mismatch".to_owned());
            }
            let rec_acc = parse_whole_ledger_qty(&accepted_qty.value(), "accepted_qty")?;
            if rec_acc != eval.accepted_qty {
                return Err("nh_reconcile_accepted_qty_mismatch".to_owned());
            }
            Ok(())
        }
        LedgerState::Sending | LedgerState::Unknown { .. } => Ok(()),
    }
}

fn verify_prior_monotonicity(
    record: &LedgerRecord,
    eval: &EvaluatedNhReconcile,
    next_status: ReconcileStatus,
    observed_at: UtcInstant,
) -> Result<(), String> {
    let Some(prev) = &record.reconciled else {
        return Ok(());
    };
    if prev.vendor_id != eval.vendor_id {
        return Err("nh_reconcile_vendor_id_changed".to_owned());
    }
    if observed_at.utc() < prev.last_observed_at.utc() {
        return Err("nh_reconcile_timestamp_regressed".to_owned());
    }
    if prev.status == ReconcileStatus::Closed && next_status != ReconcileStatus::Closed {
        return Err("nh_reconcile_closed_order_reopened".to_owned());
    }
    let prev_acc = parse_whole_ledger_qty(&prev.accepted_qty.value(), "prev_accepted")?;
    let prev_filled = parse_whole_ledger_qty(&prev.cumulative_filled.value(), "prev_filled")?;
    let prev_cancelled =
        parse_whole_ledger_qty(&prev.confirmed_cancelled.value(), "prev_cancelled")?;
    let prev_rem = parse_whole_ledger_qty(&prev.open_remaining.value(), "prev_remaining")?;
    if eval.accepted_qty != prev_acc {
        return Err("nh_reconcile_accepted_qty_changed".to_owned());
    }
    if eval.filled < prev_filled {
        return Err("nh_reconcile_filled_qty_regressed".to_owned());
    }
    if eval.cancelled < prev_cancelled {
        return Err("nh_reconcile_cancelled_qty_regressed".to_owned());
    }
    if eval.remaining > prev_rem {
        return Err("nh_reconcile_remaining_qty_increased".to_owned());
    }
    Ok(())
}

fn parse_whole_ledger_qty(text: &str, label: &str) -> Result<u64, String> {
    let dec = parse_strict_decimal(text)
        .filter(|d| *d >= Decimal::ZERO && d.fract().is_zero())
        .ok_or_else(|| format!("nh_reconcile_corrupt_{label}"))?;
    u64::try_from(dec).map_err(|_| format!("nh_reconcile_overflow_{label}"))
}
