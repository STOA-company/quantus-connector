//! Pure exact-Decimal conservation evaluator for GRVT order + fill_history reconciliation.
use std::collections::BTreeMap;

use qb_types::{time::UtcInstant, Observed, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::grvt::{
        env::format_grvt_decimal, errors::GrvtOrderStatus, read::GrvtOrderStatusSnapshot,
        read_orders_parse::ParsedGrvtFill,
    },
    core::parse_strict_decimal,
    order::{LedgerRecord, LedgerState},
    reconcile::{ReconcileSnapshot, ReconcileStatus, RecordedCancel, RecordedFill},
};

pub(crate) fn evaluate_grvt_reconcile(
    account_id: &str,
    record: &LedgerRecord,
    order: &GrvtOrderStatusSnapshot,
    order_id: &str,
    fills_raw: &[ParsedGrvtFill],
    pages_fetched: usize,
    last_observed_at: UtcInstant,
) -> Observed<ReconcileSnapshot> {
    match evaluate_inner(
        account_id,
        record,
        order,
        order_id,
        fills_raw,
        pages_fetched,
        last_observed_at,
    ) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn evaluate_inner(
    account_id: &str,
    record: &LedgerRecord,
    order: &GrvtOrderStatusSnapshot,
    order_id: &str,
    fills_raw: &[ParsedGrvtFill],
    pages_fetched: usize,
    last_observed_at: UtcInstant,
) -> Result<ReconcileSnapshot, String> {
    let (accepted_dec, traded_dec) =
        validate_order_against_record(account_id, record, order, order_id)?;
    let fills = collect_deduped_fills(record, order, order_id, fills_raw)?;
    let cumulative_filled = sum_fill_quantities(&fills)?;
    if cumulative_filled != traded_dec {
        return Err("grvt_reconcile_fills_mismatch_traded_size".to_owned());
    }
    if cumulative_filled > accepted_dec {
        return Err("grvt_reconcile_overfill".to_owned());
    }
    let (open_remaining, confirmed_cancelled, status) =
        classify_state_quantities(order, accepted_dec, cumulative_filled)?;
    let accounted = cumulative_filled
        .checked_add(confirmed_cancelled)
        .and_then(|s| s.checked_add(open_remaining))
        .ok_or_else(|| "grvt_reconcile_qty_overflow".to_owned())?;
    if accounted != accepted_dec {
        return Err("grvt_reconcile_conservation_mismatch".to_owned());
    }
    let cancels = build_cancel_map(record, order_id, order.observed_at, confirmed_cancelled)?;
    Ok(ReconcileSnapshot {
        account_id: account_id.to_owned(),
        client_order_id: record.client_order_id.clone(),
        vendor_id: order_id.to_owned(),
        accepted_qty: dec_to_qty(accepted_dec, "accepted_qty")?,
        cumulative_filled: dec_to_qty(cumulative_filled, "cumulative_filled")?,
        confirmed_cancelled: dec_to_qty(confirmed_cancelled, "confirmed_cancelled")?,
        open_remaining: dec_to_qty(open_remaining, "open_remaining")?,
        fills,
        cancels,
        status,
        pages_fetched,
        last_observed_at,
    })
}

fn validate_order_against_record(
    account_id: &str,
    record: &LedgerRecord,
    order: &GrvtOrderStatusSnapshot,
    order_id: &str,
) -> Result<(Decimal, Decimal), String> {
    if record.intent_key.account_id != account_id {
        return Err("grvt_reconcile_account_mismatch".to_owned());
    }
    if !record.client_order_id.is_empty()
        && order.client_order_id.as_deref() != Some(record.client_order_id.as_str())
    {
        return Err("grvt_reconcile_client_order_id_mismatch".to_owned());
    }
    if order.side != record.intent_key.side {
        return Err("grvt_reconcile_side_mismatch".to_owned());
    }
    if let Some(prior_vendor) = prior_vendor_id(record) {
        if prior_vendor != order_id {
            return Err("grvt_reconcile_order_id_mismatch".to_owned());
        }
    }
    let requested = parse_strict_decimal(&record.requested_qty.value())
        .filter(|d| *d > Decimal::ZERO)
        .ok_or_else(|| "grvt_reconcile_corrupt_requested_qty".to_owned())?;
    let accepted = parse_strict_decimal(&order.size.value())
        .filter(|d| *d > Decimal::ZERO)
        .ok_or_else(|| "grvt_reconcile_invalid_accepted_qty".to_owned())?;
    if accepted > requested {
        return Err("grvt_reconcile_size_exceeds_requested_qty".to_owned());
    }
    if let Some(prev) = &record.reconciled {
        let prev_acc = parse_strict_decimal(&prev.accepted_qty.value())
            .ok_or_else(|| "grvt_reconcile_corrupt_prev_accepted_qty".to_owned())?;
        if accepted != prev_acc {
            return Err("grvt_reconcile_accepted_qty_mismatch".to_owned());
        }
    }
    let traded = parse_strict_decimal(&order.traded_size.value())
        .filter(|d| *d >= Decimal::ZERO)
        .ok_or_else(|| "grvt_reconcile_invalid_traded_size".to_owned())?;
    Ok((accepted, traded))
}

fn collect_deduped_fills(
    record: &LedgerRecord,
    order: &GrvtOrderStatusSnapshot,
    order_id: &str,
    fills_raw: &[ParsedGrvtFill],
) -> Result<BTreeMap<String, RecordedFill>, String> {
    let mut fills = record
        .reconciled
        .as_ref()
        .map(|snap| snap.fills.clone())
        .unwrap_or_default();
    for item in fills_raw {
        if item.instrument != order.instrument {
            return Err("grvt_reconcile_fill_instrument_mismatch".to_owned());
        }
        if item.order_id != order_id {
            return Err("grvt_reconcile_fill_order_id_mismatch".to_owned());
        }
        if let Some(cid) = &item.client_order_id {
            if !record.client_order_id.is_empty() && cid != &record.client_order_id {
                return Err("grvt_reconcile_fill_client_order_id_mismatch".to_owned());
            }
        }
        if item.fill.price.currency() != &record.order_currency {
            return Err("grvt_reconcile_fill_currency_mismatch".to_owned());
        }
        if let Some(existing) = fills.get(&item.fill.execution_id) {
            if existing.qty != item.fill.qty || existing.price != item.fill.price {
                return Err("grvt_reconcile_conflicting_duplicate_fill".to_owned());
            }
        } else {
            fills.insert(item.fill.execution_id.clone(), item.fill.clone());
        }
    }
    Ok(fills)
}

fn classify_state_quantities(
    order: &GrvtOrderStatusSnapshot,
    accepted: Decimal,
    filled: Decimal,
) -> Result<(Decimal, Decimal, ReconcileStatus), String> {
    match order.status {
        GrvtOrderStatus::Pending | GrvtOrderStatus::Open => {
            let remaining = accepted
                .checked_sub(filled)
                .ok_or_else(|| "grvt_reconcile_qty_underflow".to_owned())?;
            if remaining <= Decimal::ZERO {
                return Err("grvt_reconcile_open_zero_remaining".to_owned());
            }
            Ok((remaining, Decimal::ZERO, ReconcileStatus::Open))
        }
        GrvtOrderStatus::Filled => {
            if filled != accepted {
                return Err("grvt_reconcile_filled_qty_mismatch".to_owned());
            }
            Ok((Decimal::ZERO, Decimal::ZERO, ReconcileStatus::Closed))
        }
        GrvtOrderStatus::Cancelled => {
            let cancelled = accepted
                .checked_sub(filled)
                .ok_or_else(|| "grvt_reconcile_qty_underflow".to_owned())?;
            Ok((Decimal::ZERO, cancelled, ReconcileStatus::Closed))
        }
        GrvtOrderStatus::Rejected => {
            if order
                .reject_reason
                .is_some_and(|r| r.is_inconclusive_unknown())
            {
                return Err("grvt_reconcile_overlapping_client_order_id".to_owned());
            }
            if !filled.is_zero() {
                return Err("grvt_reconcile_rejected_with_fills".to_owned());
            }
            Ok((Decimal::ZERO, accepted, ReconcileStatus::Closed))
        }
        GrvtOrderStatus::Unrecognized => Err("grvt_reconcile_unrecognized_status".to_owned()),
    }
}

fn build_cancel_map(
    record: &LedgerRecord,
    order_id: &str,
    observed_at: UtcInstant,
    confirmed_cancelled: Decimal,
) -> Result<BTreeMap<String, RecordedCancel>, String> {
    let mut cancels = record
        .reconciled
        .as_ref()
        .map(|s| s.cancels.clone())
        .unwrap_or_default();
    if confirmed_cancelled.is_zero() {
        if !cancels.is_empty() {
            return Err("grvt_reconcile_unexpected_prior_cancel".to_owned());
        }
        return Ok(cancels);
    }
    let cancel_id = format!("grvt-cancel-{order_id}");
    let qty = dec_to_qty(confirmed_cancelled, "confirmed_cancelled")?;
    let keep = cancels.get(&cancel_id).is_some_and(|c| c.qty == qty);
    if !keep {
        cancels.insert(
            cancel_id.clone(),
            RecordedCancel {
                cancel_id,
                qty,
                sequence: 0,
                occurred_at_unix_secs: observed_at.utc().unix_timestamp(),
            },
        );
    }
    Ok(cancels)
}

fn prior_vendor_id(record: &LedgerRecord) -> Option<&str> {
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

fn sum_fill_quantities(fills: &BTreeMap<String, RecordedFill>) -> Result<Decimal, String> {
    let mut total = Decimal::ZERO;
    for fill in fills.values() {
        let qty = parse_strict_decimal(&fill.qty.value())
            .ok_or_else(|| "grvt_reconcile_invalid_fill_qty".to_owned())?;
        total = total
            .checked_add(qty)
            .ok_or_else(|| "grvt_reconcile_qty_overflow".to_owned())?;
    }
    Ok(total)
}

fn dec_to_qty(value: Decimal, label: &str) -> Result<Qty, String> {
    Qty::parse(&format_grvt_decimal(value)).map_err(|_| format!("grvt_reconcile_invalid_{label}"))
}
