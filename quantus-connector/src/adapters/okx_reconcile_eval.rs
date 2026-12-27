//! Pure exact-decimal conservation evaluator and query builders for OKX order reconciliation.
use std::collections::BTreeMap;

use qb_types::{time::UtcInstant, Observed, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::{
        okx_reconcile::{OkxExchangeOrderState, OkxOrderStatusSnapshot},
        okx_reconcile_parse::{extract_okx_quote_currency, ParsedOkxFill},
    },
    core::parse_strict_decimal,
    order::{LedgerRecord, LedgerState},
    reconcile::{ReconcileSnapshot, ReconcileStatus, RecordedCancel, RecordedFill},
};

pub(crate) fn evaluate_okx_reconcile(
    account_id: &str,
    record: &LedgerRecord,
    order: &OkxOrderStatusSnapshot,
    fills_raw: &[ParsedOkxFill],
    pages_fetched: usize,
    last_observed_at: UtcInstant,
) -> Observed<ReconcileSnapshot> {
    match evaluate_okx_reconcile_inner(
        account_id,
        record,
        order,
        fills_raw,
        pages_fetched,
        last_observed_at,
    ) {
        Ok(snapshot) => Observed::Known(snapshot),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn evaluate_okx_reconcile_inner(
    account_id: &str,
    record: &LedgerRecord,
    order: &OkxOrderStatusSnapshot,
    fills_raw: &[ParsedOkxFill],
    pages_fetched: usize,
    last_observed_at: UtcInstant,
) -> Result<ReconcileSnapshot, String> {
    let (accepted_dec, acc_fill_dec) = validate_order_against_record(account_id, record, order)?;
    let fills = collect_deduped_fills(record, order, fills_raw)?;
    let cumulative_filled = sum_fill_quantities(&fills)?;
    if cumulative_filled != acc_fill_dec {
        return Err("okx_reconcile_fills_mismatch_acc_fill".to_owned());
    }
    if cumulative_filled > accepted_dec {
        return Err("okx_reconcile_overfill".to_owned());
    }
    let (open_remaining, confirmed_cancelled, status) =
        classify_state_quantities(order.state, accepted_dec, cumulative_filled)?;
    let accounted = cumulative_filled
        .checked_add(confirmed_cancelled)
        .and_then(|sum| sum.checked_add(open_remaining))
        .ok_or_else(|| "okx_reconcile_qty_overflow".to_owned())?;
    if accounted != accepted_dec {
        return Err("okx_reconcile_conservation_mismatch".to_owned());
    }
    let cancels = build_cancel_map(record, order, confirmed_cancelled)?;
    Ok(ReconcileSnapshot {
        account_id: account_id.to_owned(),
        client_order_id: record.client_order_id.clone(),
        vendor_id: order.ord_id.clone(),
        accepted_qty: decimal_to_qty(accepted_dec, "accepted_qty")?,
        cumulative_filled: decimal_to_qty(cumulative_filled, "cumulative_filled")?,
        confirmed_cancelled: decimal_to_qty(confirmed_cancelled, "confirmed_cancelled")?,
        open_remaining: decimal_to_qty(open_remaining, "open_remaining")?,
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
    order: &OkxOrderStatusSnapshot,
) -> Result<(Decimal, Decimal), String> {
    if record.intent_key.account_id != account_id {
        return Err("okx_reconcile_account_mismatch".to_owned());
    }
    if record.intent_key.instrument_id != order.inst_id {
        return Err("okx_reconcile_inst_id_mismatch".to_owned());
    }
    if !record.client_order_id.is_empty()
        && order.cl_ord_id.as_deref() != Some(record.client_order_id.as_str())
    {
        return Err("okx_reconcile_cl_ord_id_mismatch".to_owned());
    }
    if let Some(prior_vendor) = prior_record_vendor_id(record) {
        if prior_vendor != order.ord_id {
            return Err("okx_reconcile_ord_id_mismatch".to_owned());
        }
    }
    if order
        .side
        .is_some_and(|side| side != record.intent_key.side)
    {
        return Err("okx_reconcile_side_mismatch".to_owned());
    }
    // `sz` is quote and `accFillSz` is base here; subtracting them would invent a remainder.
    if order.sz_in_quote_ccy {
        return Err("okx_reconcile_quote_ccy_unit_ambiguous".to_owned());
    }
    let quote_ccy = extract_okx_quote_currency(&order.inst_id)?;
    if quote_ccy != record.order_currency {
        return Err("okx_reconcile_currency_mismatch".to_owned());
    }
    let requested_qty = parse_strict_decimal(&record.requested_qty.value())
        .filter(|val| *val > Decimal::ZERO)
        .ok_or_else(|| "okx_reconcile_corrupt_ledger_requested_qty".to_owned())?;
    let accepted_dec = parse_strict_decimal(&order.sz.value())
        .filter(|val| *val > Decimal::ZERO)
        .ok_or_else(|| "okx_reconcile_invalid_accepted_qty".to_owned())?;
    if accepted_dec > requested_qty {
        return Err("okx_reconcile_accepted_qty_exceeds_intent".to_owned());
    }
    if let Some(prev) = &record.reconciled {
        let prev_accepted = parse_strict_decimal(&prev.accepted_qty.value())
            .ok_or_else(|| "okx_reconcile_corrupt_ledger_accepted_qty".to_owned())?;
        if accepted_dec != prev_accepted {
            return Err("okx_reconcile_accepted_qty_mismatch".to_owned());
        }
    }
    let acc_fill_dec = parse_strict_decimal(&order.acc_fill_sz.value())
        .filter(|val| *val >= Decimal::ZERO)
        .ok_or_else(|| "okx_reconcile_invalid_acc_fill_sz".to_owned())?;
    Ok((accepted_dec, acc_fill_dec))
}

fn collect_deduped_fills(
    record: &LedgerRecord,
    order: &OkxOrderStatusSnapshot,
    fills_raw: &[ParsedOkxFill],
) -> Result<BTreeMap<String, RecordedFill>, String> {
    let mut fills = record
        .reconciled
        .as_ref()
        .map(|snap| snap.fills.clone())
        .unwrap_or_default();
    for item in fills_raw {
        if item.inst_id != order.inst_id {
            return Err("okx_reconcile_fill_inst_mismatch".to_owned());
        }
        if item.ord_id != order.ord_id {
            return Err("okx_reconcile_fill_ord_id_mismatch".to_owned());
        }
        if let Some(cl_id) = &item.cl_ord_id {
            if cl_id != &record.client_order_id {
                return Err("okx_reconcile_fill_cl_ord_id_mismatch".to_owned());
            }
        }
        if item.side.is_some_and(|side| side != record.intent_key.side) {
            return Err("okx_reconcile_fill_side_mismatch".to_owned());
        }
        if item.fill.price.currency() != &record.order_currency {
            return Err("okx_reconcile_fill_currency_mismatch".to_owned());
        }
        if let Some(existing) = fills.get(&item.fill.execution_id) {
            if existing != &item.fill {
                return Err("okx_reconcile_conflicting_duplicate_fill".to_owned());
            }
        } else {
            fills.insert(item.fill.execution_id.clone(), item.fill.clone());
        }
    }
    Ok(fills)
}

fn classify_state_quantities(
    state: OkxExchangeOrderState,
    accepted: Decimal,
    filled: Decimal,
) -> Result<(Decimal, Decimal, ReconcileStatus), String> {
    match state {
        OkxExchangeOrderState::PartiallyFilled if filled.is_zero() => {
            Err("okx_reconcile_partial_state_zero_fills".to_owned())
        }
        OkxExchangeOrderState::Live | OkxExchangeOrderState::PartiallyFilled => {
            let remaining = accepted
                .checked_sub(filled)
                .ok_or_else(|| "okx_reconcile_qty_underflow".to_owned())?;
            if remaining <= Decimal::ZERO {
                return Err("okx_reconcile_open_state_zero_remaining".to_owned());
            }
            Ok((remaining, Decimal::ZERO, ReconcileStatus::Open))
        }
        OkxExchangeOrderState::Filled => {
            if filled != accepted {
                return Err("okx_reconcile_filled_state_qty_mismatch".to_owned());
            }
            Ok((Decimal::ZERO, Decimal::ZERO, ReconcileStatus::Closed))
        }
        OkxExchangeOrderState::Canceled | OkxExchangeOrderState::MmpCanceled => {
            let cancelled = accepted
                .checked_sub(filled)
                .ok_or_else(|| "okx_reconcile_qty_underflow".to_owned())?;
            Ok((Decimal::ZERO, cancelled, ReconcileStatus::Closed))
        }
    }
}

fn build_cancel_map(
    record: &LedgerRecord,
    order: &OkxOrderStatusSnapshot,
    confirmed_cancelled: Decimal,
) -> Result<BTreeMap<String, RecordedCancel>, String> {
    let mut cancels = record
        .reconciled
        .as_ref()
        .map(|snap| snap.cancels.clone())
        .unwrap_or_default();
    if confirmed_cancelled.is_zero() {
        if !cancels.is_empty() {
            return Err("okx_reconcile_unexpected_prior_cancel".to_owned());
        }
        return Ok(cancels);
    }
    let cancel_id = format!("okx-cancel-{}", order.ord_id);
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

fn prior_record_vendor_id(record: &LedgerRecord) -> Option<&str> {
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
            .ok_or_else(|| "okx_reconcile_invalid_fill_qty".to_owned())?;
        total = total
            .checked_add(qty)
            .ok_or_else(|| "okx_reconcile_qty_overflow".to_owned())?;
    }
    Ok(total)
}

fn decimal_to_qty(value: Decimal, label: &str) -> Result<Qty, String> {
    Qty::parse(&value.normalize().to_string()).map_err(|_| format!("okx_reconcile_invalid_{label}"))
}
