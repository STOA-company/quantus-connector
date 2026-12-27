//! Conservation-, monotonicity-, and PG16-idempotent [`ReconcileSnapshot`] construction for LS.
use std::collections::BTreeMap;

use qb_types::{time::UtcInstant, Observed};
use rust_decimal::Decimal;

use crate::{
    adapters::ls::{
        order_client_id::is_ls_cancel_client_order_id,
        parse::{canonical_ls_order_id, currency_for_market, normalize_input_symbol, u64_to_qty},
        reconcile_eval::EvaluatedLsReconcile,
    },
    core::{parse_strict_decimal, Market},
    order::{LedgerRecord, LedgerState},
    reconcile::{ReconcileSnapshot, ReconcileStatus, RecordedCancel},
};

pub(crate) struct LsSnapshotCtx<'a> {
    pub(crate) account_ref: &'a str,
    pub(crate) market: Market,
    pub(crate) expected_symbol: &'a str,
    pub(crate) record: &'a LedgerRecord,
    pub(crate) pages_fetched: usize,
    pub(crate) observed_at: UtcInstant,
}

/// Builds a conservation-, monotonicity-, and `vendor_id`-verified [`ReconcileSnapshot`].
pub(crate) fn build_ls_reconcile_snapshot(
    ctx: &LsSnapshotCtx<'_>,
    eval: &EvaluatedLsReconcile,
) -> Observed<ReconcileSnapshot> {
    match build_snapshot_inner(ctx, eval) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn build_snapshot_inner(
    ctx: &LsSnapshotCtx<'_>,
    eval: &EvaluatedLsReconcile,
) -> Result<ReconcileSnapshot, String> {
    if ctx.record.intent_key.account_id != ctx.account_ref {
        return Err("ls_reconcile_account_mismatch".to_owned());
    }
    let Some(rec_sym) = normalize_input_symbol(ctx.market, &ctx.record.intent_key.instrument_id)
    else {
        return Err("ls_reconcile_invalid_ledger_symbol".to_owned());
    };
    if rec_sym != ctx.expected_symbol || eval.symbol != ctx.expected_symbol {
        return Err("ls_reconcile_symbol_mismatch".to_owned());
    }
    if ctx.record.order_currency != currency_for_market(ctx.market)? {
        return Err("ls_reconcile_currency_mismatch".to_owned());
    }

    if is_ls_cancel_client_order_id(&ctx.record.client_order_id) {
        return Err("ls_reconcile_cancel_intent_mixup".to_owned());
    }
    // LS responses omit the client ID. Match the stored venue ID and preserve its exact spelling.
    let vendor_id = match prior_record_vendor_id(ctx.record) {
        Some(prior) => {
            let Some(prior_canonical) = canonical_ls_order_id(prior) else {
                return Err("ls_reconcile_invalid_ledger_vendor_id".to_owned());
            };
            if prior_canonical != eval.canonical_order_id {
                return Err("ls_reconcile_order_id_mismatch".to_owned());
            }
            prior.to_owned()
        }
        None => return Err("ls_unknown_intent_lacks_vendor_id_linkage".to_owned()),
    };

    let req_dec = parse_strict_decimal(&ctx.record.requested_qty.value())
        .filter(|d| *d > Decimal::ZERO && d.fract().is_zero())
        .ok_or_else(|| "ls_reconcile_corrupt_requested_qty".to_owned())?;
    let acc_dec = Decimal::from(eval.accepted_qty);
    if acc_dec > req_dec {
        return Err("ls_reconcile_accepted_exceeds_requested".to_owned());
    }
    let accounted = eval
        .filled
        .checked_add(eval.cancelled)
        .and_then(|s| s.checked_add(eval.remaining));
    if accounted != Some(eval.accepted_qty) {
        return Err("ls_reconcile_conservation_violation".to_owned());
    }
    verify_monotonicity(ctx.record, eval, ctx.observed_at)?;

    let fills = ctx
        .record
        .reconciled
        .as_ref()
        .map(|s| s.fills.clone())
        .unwrap_or_default();
    let cancels = merge_cancel_records(
        ctx.record,
        &eval.confirmed_cancels,
        eval.cancelled,
        ctx.observed_at,
    )?;
    let status = if eval.remaining == 0 {
        ReconcileStatus::Closed
    } else {
        ReconcileStatus::Open
    };
    Ok(ReconcileSnapshot {
        account_id: ctx.account_ref.to_owned(),
        client_order_id: ctx.record.client_order_id.clone(),
        vendor_id,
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

fn verify_monotonicity(
    record: &LedgerRecord,
    eval: &EvaluatedLsReconcile,
    observed_at: UtcInstant,
) -> Result<(), String> {
    let Some(prev) = &record.reconciled else {
        return Ok(());
    };
    if prev.last_observed_at.utc() > observed_at.utc() {
        return Err("ls_reconcile_observed_at_regressed".to_owned());
    }
    if prev.status == ReconcileStatus::Closed && eval.remaining > 0 {
        return Err("ls_reconcile_closed_reopened".to_owned());
    }
    let prev_acc = parse_whole_ledger_qty(&prev.accepted_qty.value(), "prev_accepted")?;
    let prev_filled = parse_whole_ledger_qty(&prev.cumulative_filled.value(), "prev_filled")?;
    let prev_cancelled =
        parse_whole_ledger_qty(&prev.confirmed_cancelled.value(), "prev_cancelled")?;
    let prev_rem = parse_whole_ledger_qty(&prev.open_remaining.value(), "prev_remaining")?;
    if eval.accepted_qty != prev_acc {
        return Err("ls_reconcile_accepted_qty_changed".to_owned());
    }
    if eval.filled < prev_filled {
        return Err("ls_reconcile_filled_qty_regressed".to_owned());
    }
    if eval.cancelled < prev_cancelled {
        return Err("ls_reconcile_cancelled_qty_regressed".to_owned());
    }
    if eval.remaining > prev_rem {
        return Err("ls_reconcile_remaining_qty_increased".to_owned());
    }
    Ok(())
}

fn parse_whole_ledger_qty(text: &str, label: &str) -> Result<u64, String> {
    let dec = parse_strict_decimal(text)
        .filter(|d| *d >= Decimal::ZERO && d.fract().is_zero())
        .ok_or_else(|| format!("ls_reconcile_corrupt_{label}"))?;
    u64::try_from(dec).map_err(|_| format!("ls_reconcile_overflow_{label}"))
}

/// Idempotently merges newly confirmed cancels into prior recorded cancels, preserving original
/// `sequence` and `occurred_at_unix_secs` for previously seen `cancel_id`s and checking exact sum.
fn merge_cancel_records(
    record: &LedgerRecord,
    confirmed_cancels: &[(String, u64)],
    expected_cancelled: u64,
    observed_at: UtcInstant,
) -> Result<BTreeMap<String, RecordedCancel>, String> {
    let mut cancels = record
        .reconciled
        .as_ref()
        .map(|s| s.cancels.clone())
        .unwrap_or_default();
    let mut next_seq = cancels
        .values()
        .map(|c| c.sequence)
        .max()
        .map_or(0, |m| m.saturating_add(1));
    let ts = observed_at.utc().unix_timestamp();
    for (cancel_id, qty) in confirmed_cancels {
        let cancel_qty = u64_to_qty(*qty, "cancel_qty")?;
        if let Some(existing) = cancels.get(cancel_id) {
            if existing.qty != cancel_qty {
                return Err("ls_reconcile_conflicting_cancel_qty".to_owned());
            }
        } else {
            cancels.insert(
                cancel_id.clone(),
                RecordedCancel {
                    cancel_id: cancel_id.clone(),
                    qty: cancel_qty,
                    sequence: next_seq,
                    occurred_at_unix_secs: ts,
                },
            );
            next_seq = next_seq.saturating_add(1);
        }
    }
    if !cancels.is_empty() {
        let mut total = 0_u64;
        for entry in cancels.values() {
            let q = parse_whole_ledger_qty(&entry.qty.value(), "cancel_event")?;
            total = total
                .checked_add(q)
                .ok_or_else(|| "ls_reconcile_cancel_sum_overflow".to_owned())?;
        }
        if total != expected_cancelled {
            return Err("ls_reconcile_cancel_event_sum_mismatch".to_owned());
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
