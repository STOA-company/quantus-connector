//! Pure exact-Decimal conservation evaluator for Bitget order + fills reconciliation.
use std::collections::BTreeMap;

use qb_types::{time::UtcInstant, Observed, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::bitget::{
        order_ledger_finish::extract_quote_coin_vendor_id,
        types::{
            bitget_format_plain_decimal, from_native_symbol, BitgetExchangeOrderState,
            BitgetOrderStatusSnapshot, BitgetOrderUnit, BitgetTradeFill,
        },
    },
    core::{parse_strict_decimal, Product},
    order::{LedgerRecord, LedgerState},
    reconcile::{ReconcileSnapshot, ReconcileStatus, RecordedCancel, RecordedFill},
};

/// Explicit inputs to the pure Bitget exact-Decimal conservation evaluator.
#[derive(Debug, Clone, Copy)]
pub struct BitgetReconcileInput<'a> {
    pub account_id: &'a str,
    pub product: Product,
    pub demo: bool,
    pub record: &'a LedgerRecord,
    pub order: &'a BitgetOrderStatusSnapshot,
    pub fills: &'a [BitgetTradeFill],
    pub pages_fetched: usize,
    pub last_observed_at: UtcInstant,
}

/// Evaluates exact conservation (`filled + cancelled + open == accepted`) for a Bitget order.
///
/// Spot market BUY orders (`BitgetOrderUnit::QuoteCoin`) fail closed to `Observed::Unknown`
/// rather than mixing quote-currency budget (`USDT`) with base-currency fills.
pub fn bitget_evaluate_reconcile(input: &BitgetReconcileInput<'_>) -> Observed<ReconcileSnapshot> {
    match evaluate_inner(input) {
        Ok(snapshot) => Observed::Known(snapshot),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn evaluate_inner(input: &BitgetReconcileInput<'_>) -> Result<ReconcileSnapshot, String> {
    let (accepted_dec, cum_exec_dec) = validate_order_against_record(
        input.account_id,
        input.product,
        input.demo,
        input.record,
        input.order,
    )?;
    let fills = collect_deduped_fills(input.record, input.order, input.fills)?;
    let cumulative_filled = sum_fill_quantities(&fills)?;
    if cumulative_filled != cum_exec_dec {
        return Err("bitget_reconcile_fills_mismatch_cum_exec_qty".to_owned());
    }
    if cumulative_filled > accepted_dec {
        return Err("bitget_reconcile_overfill".to_owned());
    }
    let (open_remaining, confirmed_cancelled, status) =
        classify_state_quantities(input.order.state, accepted_dec, cumulative_filled)?;
    let accounted = cumulative_filled
        .checked_add(confirmed_cancelled)
        .and_then(|sum| sum.checked_add(open_remaining))
        .ok_or_else(|| "bitget_reconcile_qty_overflow".to_owned())?;
    if accounted != accepted_dec {
        return Err("bitget_reconcile_conservation_mismatch".to_owned());
    }
    let cancels = build_cancel_map(input.record, input.order, confirmed_cancelled)?;
    Ok(ReconcileSnapshot {
        account_id: input.account_id.to_owned(),
        client_order_id: input.record.client_order_id.clone(),
        vendor_id: input.order.order_id.clone(),
        accepted_qty: decimal_to_qty(accepted_dec, "accepted_qty")?,
        cumulative_filled: decimal_to_qty(cumulative_filled, "cumulative_filled")?,
        confirmed_cancelled: decimal_to_qty(confirmed_cancelled, "confirmed_cancelled")?,
        open_remaining: decimal_to_qty(open_remaining, "open_remaining")?,
        fills,
        cancels,
        status,
        pages_fetched: input.pages_fetched,
        last_observed_at: input.last_observed_at,
    })
}

fn validate_order_against_record(
    account_id: &str,
    product: Product,
    demo: bool,
    record: &LedgerRecord,
    order: &BitgetOrderStatusSnapshot,
) -> Result<(Decimal, Decimal), String> {
    if record.intent_key.account_id != account_id {
        return Err("bitget_reconcile_account_mismatch".to_owned());
    }
    if record.intent_key.instrument_id != order.symbol {
        return Err("bitget_reconcile_symbol_mismatch".to_owned());
    }
    if record.intent_key.side != order.side {
        return Err("bitget_reconcile_side_mismatch".to_owned());
    }
    if let Some(echo_cid) = order.client_oid.as_deref() {
        if !record.client_order_id.is_empty() && echo_cid != record.client_order_id {
            return Err("bitget_reconcile_client_oid_mismatch".to_owned());
        }
    } else if !record.client_order_id.is_empty() {
        return Err("bitget_reconcile_client_oid_mismatch".to_owned());
    }
    if let Some(prior_vendor) = prior_record_vendor_id(record) {
        if prior_vendor != order.order_id {
            return Err("bitget_reconcile_order_id_mismatch".to_owned());
        }
    }
    // `unit` is a public field, so derive it again instead of trusting it alone.
    let derived_unit = BitgetOrderUnit::for_order(product, order.order_type, order.side);
    if order.unit == BitgetOrderUnit::QuoteCoin
        || derived_unit == BitgetOrderUnit::QuoteCoin
        || extract_quote_coin_vendor_id(record).is_some()
    {
        return Err("bitget_reconcile_quote_coin_unit_ambiguous".to_owned());
    }
    let (_, quote_ccy) = from_native_symbol(product, demo, &order.native_symbol)
        .ok_or_else(|| "bitget_reconcile_invalid_symbol".to_owned())?;
    if quote_ccy != record.order_currency {
        return Err("bitget_reconcile_currency_mismatch".to_owned());
    }
    let requested_qty = parse_strict_decimal(&record.requested_qty.value())
        .filter(|val| *val > Decimal::ZERO)
        .ok_or_else(|| "bitget_reconcile_corrupt_ledger_requested_qty".to_owned())?;
    let order_base = order
        .requested_base_qty
        .as_ref()
        .ok_or_else(|| "bitget_reconcile_missing_base_qty".to_owned())?;
    let accepted_dec = parse_strict_decimal(&order_base.value())
        .filter(|val| *val > Decimal::ZERO)
        .ok_or_else(|| "bitget_reconcile_invalid_accepted_qty".to_owned())?;
    if accepted_dec > requested_qty {
        return Err("bitget_reconcile_accepted_qty_exceeds_intent".to_owned());
    }
    if let Some(prev) = &record.reconciled {
        let prev_accepted = parse_strict_decimal(&prev.accepted_qty.value())
            .ok_or_else(|| "bitget_reconcile_corrupt_ledger_accepted_qty".to_owned())?;
        if accepted_dec != prev_accepted {
            return Err("bitget_reconcile_accepted_qty_mismatch".to_owned());
        }
    }
    let cum_exec_dec = parse_strict_decimal(&order.filled_base_qty.value())
        .filter(|val| *val >= Decimal::ZERO)
        .ok_or_else(|| "bitget_reconcile_invalid_cum_exec_qty".to_owned())?;
    Ok((accepted_dec, cum_exec_dec))
}

fn collect_deduped_fills(
    record: &LedgerRecord,
    order: &BitgetOrderStatusSnapshot,
    fills_raw: &[BitgetTradeFill],
) -> Result<BTreeMap<String, RecordedFill>, String> {
    let mut fills = record
        .reconciled
        .as_ref()
        .map(|snap| snap.fills.clone())
        .unwrap_or_default();
    for item in fills_raw {
        if item.symbol != order.symbol {
            return Err("bitget_reconcile_fill_symbol_mismatch".to_owned());
        }
        if item.order_id != order.order_id {
            return Err("bitget_reconcile_fill_order_id_mismatch".to_owned());
        }
        if item.side != order.side {
            return Err("bitget_reconcile_fill_side_mismatch".to_owned());
        }
        if item.price.currency() != &record.order_currency {
            return Err("bitget_reconcile_fill_currency_mismatch".to_owned());
        }
        if !is_positive(&item.qty.value()) || !is_positive(&item.price.amount()) {
            return Err("bitget_reconcile_non_positive_fill".to_owned());
        }
        let recorded = RecordedFill {
            execution_id: item.trade_id.clone(),
            qty: item.qty.clone(),
            price: item.price.clone(),
            sequence: 0,
            occurred_at_unix_secs: item.timestamp_ms.div_euclid(1000),
        };
        if let Some(existing) = fills.get(&recorded.execution_id) {
            if existing != &recorded {
                return Err("bitget_reconcile_conflicting_duplicate_fill".to_owned());
            }
        } else {
            fills.insert(recorded.execution_id.clone(), recorded);
        }
    }
    Ok(fills)
}

fn is_positive(text: &str) -> bool {
    parse_strict_decimal(text).is_some_and(|value| value > Decimal::ZERO)
}

fn classify_state_quantities(
    state: BitgetExchangeOrderState,
    accepted: Decimal,
    filled: Decimal,
) -> Result<(Decimal, Decimal, ReconcileStatus), String> {
    match state {
        BitgetExchangeOrderState::Live => {
            let remaining = accepted
                .checked_sub(filled)
                .ok_or_else(|| "bitget_reconcile_qty_underflow".to_owned())?;
            if remaining <= Decimal::ZERO {
                return Err("bitget_reconcile_open_state_zero_remaining".to_owned());
            }
            Ok((remaining, Decimal::ZERO, ReconcileStatus::Open))
        }
        BitgetExchangeOrderState::PartiallyFilled => {
            if filled <= Decimal::ZERO {
                return Err("bitget_reconcile_partial_state_zero_fills".to_owned());
            }
            let remaining = accepted
                .checked_sub(filled)
                .ok_or_else(|| "bitget_reconcile_qty_underflow".to_owned())?;
            if remaining <= Decimal::ZERO {
                return Err("bitget_reconcile_open_state_zero_remaining".to_owned());
            }
            Ok((remaining, Decimal::ZERO, ReconcileStatus::Open))
        }
        BitgetExchangeOrderState::Filled => {
            if filled != accepted {
                return Err("bitget_reconcile_filled_state_qty_mismatch".to_owned());
            }
            Ok((Decimal::ZERO, Decimal::ZERO, ReconcileStatus::Closed))
        }
        BitgetExchangeOrderState::Rejected => {
            if !filled.is_zero() {
                return Err("bitget_reconcile_rejected_order_has_fills".to_owned());
            }
            Ok((Decimal::ZERO, accepted, ReconcileStatus::Closed))
        }
        BitgetExchangeOrderState::Cancelled => {
            let cancelled = accepted
                .checked_sub(filled)
                .ok_or_else(|| "bitget_reconcile_qty_underflow".to_owned())?;
            Ok((Decimal::ZERO, cancelled, ReconcileStatus::Closed))
        }
    }
}

fn build_cancel_map(
    record: &LedgerRecord,
    order: &BitgetOrderStatusSnapshot,
    confirmed_cancelled: Decimal,
) -> Result<BTreeMap<String, RecordedCancel>, String> {
    let mut cancels = record
        .reconciled
        .as_ref()
        .map(|snap| snap.cancels.clone())
        .unwrap_or_default();
    if confirmed_cancelled.is_zero() {
        if !cancels.is_empty() {
            return Err("bitget_reconcile_unexpected_prior_cancel".to_owned());
        }
        return Ok(cancels);
    }
    let cancel_id = format!("bitget-cancel-{}", order.order_id);
    let qty = decimal_to_qty(confirmed_cancelled, "confirmed_cancelled")?;
    let keep_existing = cancels
        .get(&cancel_id)
        .is_some_and(|existing| existing.qty == qty);
    if !keep_existing {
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
    if let Some(vendor_id) = extract_quote_coin_vendor_id(record) {
        return Some(vendor_id);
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
            .ok_or_else(|| "bitget_reconcile_invalid_fill_qty".to_owned())?;
        total = total
            .checked_add(qty)
            .ok_or_else(|| "bitget_reconcile_qty_overflow".to_owned())?;
    }
    Ok(total)
}

fn decimal_to_qty(value: Decimal, label: &str) -> Result<Qty, String> {
    Qty::parse(&bitget_format_plain_decimal(value))
        .map_err(|_| format!("bitget_reconcile_invalid_{label}"))
}
