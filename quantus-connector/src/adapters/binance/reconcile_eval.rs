//! Pure exact-Decimal conservation evaluator for Binance order + trade fill reconciliation.
use std::collections::BTreeMap;

use qb_types::{time::UtcInstant, Observed, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::binance::{
        read_types::{BinanceExchangeOrderState, BinanceOrderStatusSnapshot, BinanceTradeFill},
        types::{format_plain_decimal, from_native_symbol},
    },
    core::{parse_strict_decimal, Product},
    order::{LedgerRecord, LedgerState},
    reconcile::{ReconcileSnapshot, ReconcileStatus, RecordedCancel, RecordedFill},
};

pub(crate) fn evaluate_binance_reconcile(
    account_id: &str,
    product: Product,
    record: &LedgerRecord,
    order: &BinanceOrderStatusSnapshot,
    trades: &[BinanceTradeFill],
    pages_fetched: usize,
    last_observed_at: UtcInstant,
) -> Observed<ReconcileSnapshot> {
    match evaluate_inner(
        account_id,
        product,
        record,
        order,
        trades,
        pages_fetched,
        last_observed_at,
    ) {
        Ok(snapshot) => Observed::Known(snapshot),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn evaluate_inner(
    account_id: &str,
    product: Product,
    record: &LedgerRecord,
    order: &BinanceOrderStatusSnapshot,
    trades: &[BinanceTradeFill],
    pages_fetched: usize,
    last_observed_at: UtcInstant,
) -> Result<ReconcileSnapshot, String> {
    let (accepted_dec, executed_dec) =
        validate_order_against_record(account_id, product, record, order)?;
    verify_fill_monotonicity(record, executed_dec)?;
    let fills = collect_deduped_fills(record, order, trades)?;
    let cumulative_filled = sum_fill_quantities(&fills)?;
    verify_fill_monotonicity(record, cumulative_filled)?;
    if cumulative_filled != executed_dec {
        return Err("binance_reconcile_fills_mismatch_executed_qty".to_owned());
    }
    if cumulative_filled > accepted_dec {
        return Err("binance_reconcile_overfill".to_owned());
    }
    let (open_remaining, confirmed_cancelled, status) =
        classify_state_quantities(order.state, accepted_dec, cumulative_filled)?;
    let accounted = cumulative_filled
        .checked_add(confirmed_cancelled)
        .and_then(|sum| sum.checked_add(open_remaining))
        .ok_or_else(|| "binance_reconcile_qty_overflow".to_owned())?;
    if accounted != accepted_dec {
        return Err("binance_reconcile_conservation_mismatch".to_owned());
    }
    let cancels = build_cancel_map(record, order, confirmed_cancelled)?;
    Ok(ReconcileSnapshot {
        account_id: account_id.to_owned(),
        client_order_id: record.client_order_id.clone(),
        vendor_id: order.order_id.clone(),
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
    product: Product,
    record: &LedgerRecord,
    order: &BinanceOrderStatusSnapshot,
) -> Result<(Decimal, Decimal), String> {
    if record.intent_key.account_id != account_id {
        return Err("binance_reconcile_account_mismatch".to_owned());
    }
    if record.intent_key.instrument_id != order.symbol {
        return Err("binance_reconcile_symbol_mismatch".to_owned());
    }
    if record.intent_key.side != order.side {
        return Err("binance_reconcile_side_mismatch".to_owned());
    }
    if !record.client_order_id.is_empty()
        && order.client_order_id.as_deref() != Some(record.client_order_id.as_str())
    {
        return Err("binance_reconcile_client_order_id_mismatch".to_owned());
    }
    if let Some(prior_vendor) = prior_record_vendor_id(record) {
        if prior_vendor != order.order_id {
            return Err("binance_reconcile_order_id_mismatch".to_owned());
        }
    }
    let (_, quote_ccy) = from_native_symbol(product, &order.native_symbol)
        .ok_or_else(|| "binance_reconcile_invalid_symbol".to_owned())?;
    if quote_ccy != record.order_currency {
        return Err("binance_reconcile_currency_mismatch".to_owned());
    }
    let requested_qty = parse_strict_decimal(&record.requested_qty.value())
        .filter(|v| *v > Decimal::ZERO)
        .ok_or_else(|| "binance_reconcile_corrupt_ledger_requested_qty".to_owned())?;
    let accepted_dec = parse_strict_decimal(&order.orig_qty.value())
        .filter(|v| *v > Decimal::ZERO)
        .ok_or_else(|| "binance_reconcile_invalid_accepted_qty".to_owned())?;
    verify_requested_vs_accepted(product, requested_qty, accepted_dec, order)?;
    if let Some(prev) = &record.reconciled {
        let prev_accepted = parse_strict_decimal(&prev.accepted_qty.value())
            .ok_or_else(|| "binance_reconcile_corrupt_ledger_accepted_qty".to_owned())?;
        if accepted_dec != prev_accepted {
            return Err("binance_reconcile_accepted_qty_mismatch".to_owned());
        }
    }
    let executed_dec = parse_strict_decimal(&order.executed_qty.value())
        .filter(|v| *v >= Decimal::ZERO)
        .ok_or_else(|| "binance_reconcile_invalid_executed_qty".to_owned())?;
    Ok((accepted_dec, executed_dec))
}

fn verify_requested_vs_accepted(
    product: Product,
    requested_qty: Decimal,
    accepted_dec: Decimal,
    order: &BinanceOrderStatusSnapshot,
) -> Result<(), String> {
    if product == Product::Spot {
        if let Some(orig_quote) = &order.orig_quote_order_qty {
            let quote_dec = parse_strict_decimal(&orig_quote.amount())
                .filter(|v| *v > Decimal::ZERO)
                .ok_or_else(|| "binance_reconcile_invalid_quote_order_qty".to_owned())?;
            if quote_dec > requested_qty {
                return Err("binance_reconcile_quote_budget_exceeds_intent".to_owned());
            }
            if let Some(spent) = &order.cumulative_quote_qty {
                if parse_strict_decimal(&spent.amount()).is_none_or(|cost| cost > quote_dec) {
                    return Err("binance_reconcile_quote_budget_overspent".to_owned());
                }
            }
            return Ok(());
        }
    }
    if accepted_dec > requested_qty {
        return Err("binance_reconcile_accepted_qty_exceeds_intent".to_owned());
    }
    Ok(())
}

fn verify_fill_monotonicity(record: &LedgerRecord, new_filled: Decimal) -> Result<(), String> {
    if let Some(prev) = &record.reconciled {
        let prev_filled = parse_strict_decimal(&prev.cumulative_filled.value())
            .ok_or_else(|| "binance_reconcile_corrupt_ledger_filled_qty".to_owned())?;
        if new_filled < prev_filled {
            return Err("binance_reconcile_non_monotonic_fill".to_owned());
        }
    }
    Ok(())
}

fn collect_deduped_fills(
    record: &LedgerRecord,
    order: &BinanceOrderStatusSnapshot,
    trades: &[BinanceTradeFill],
) -> Result<BTreeMap<String, RecordedFill>, String> {
    let mut fills = record
        .reconciled
        .as_ref()
        .map(|snap| snap.fills.clone())
        .unwrap_or_default();
    for trade in trades {
        if trade.native_symbol != order.native_symbol {
            return Err("binance_reconcile_fill_symbol_mismatch".to_owned());
        }
        if trade.order_id != order.order_id {
            return Err("binance_reconcile_fill_order_id_mismatch".to_owned());
        }
        if trade.side != order.side {
            return Err("binance_reconcile_fill_side_mismatch".to_owned());
        }
        if trade.price.currency() != &record.order_currency {
            return Err("binance_reconcile_fill_currency_mismatch".to_owned());
        }
        let seq = u64::try_from(trade.time_ms)
            .map_err(|_| "binance_reconcile_invalid_fill_time".to_owned())?;
        let recorded = RecordedFill {
            execution_id: trade.trade_id.clone(),
            qty: trade.qty.clone(),
            price: trade.price.clone(),
            sequence: seq,
            occurred_at_unix_secs: trade.time_ms.div_euclid(1_000),
        };
        if let Some(existing) = fills.get(&trade.trade_id) {
            if existing != &recorded {
                return Err("binance_reconcile_conflicting_duplicate_fill".to_owned());
            }
        } else {
            fills.insert(trade.trade_id.clone(), recorded);
        }
    }
    Ok(fills)
}

fn classify_state_quantities(
    state: BinanceExchangeOrderState,
    accepted: Decimal,
    filled: Decimal,
) -> Result<(Decimal, Decimal, ReconcileStatus), String> {
    match state {
        BinanceExchangeOrderState::New | BinanceExchangeOrderState::PendingCancel => {
            let remaining = accepted
                .checked_sub(filled)
                .ok_or_else(|| "binance_reconcile_qty_underflow".to_owned())?;
            if remaining <= Decimal::ZERO {
                return Err("binance_reconcile_open_state_zero_remaining".to_owned());
            }
            Ok((remaining, Decimal::ZERO, ReconcileStatus::Open))
        }
        BinanceExchangeOrderState::PartiallyFilled => {
            if filled <= Decimal::ZERO {
                return Err("binance_reconcile_partial_state_zero_fills".to_owned());
            }
            let remaining = accepted
                .checked_sub(filled)
                .ok_or_else(|| "binance_reconcile_qty_underflow".to_owned())?;
            if remaining <= Decimal::ZERO {
                return Err("binance_reconcile_open_state_zero_remaining".to_owned());
            }
            Ok((remaining, Decimal::ZERO, ReconcileStatus::Open))
        }
        BinanceExchangeOrderState::Filled => {
            if filled != accepted {
                return Err("binance_reconcile_filled_state_qty_mismatch".to_owned());
            }
            Ok((Decimal::ZERO, Decimal::ZERO, ReconcileStatus::Closed))
        }
        BinanceExchangeOrderState::Rejected => {
            if !filled.is_zero() {
                return Err("binance_reconcile_rejected_order_has_fills".to_owned());
            }
            Ok((Decimal::ZERO, accepted, ReconcileStatus::Closed))
        }
        BinanceExchangeOrderState::Canceled
        | BinanceExchangeOrderState::Expired
        | BinanceExchangeOrderState::ExpiredInMatch => {
            let cancelled = accepted
                .checked_sub(filled)
                .ok_or_else(|| "binance_reconcile_qty_underflow".to_owned())?;
            Ok((Decimal::ZERO, cancelled, ReconcileStatus::Closed))
        }
    }
}

fn build_cancel_map(
    record: &LedgerRecord,
    order: &BinanceOrderStatusSnapshot,
    confirmed_cancelled: Decimal,
) -> Result<BTreeMap<String, RecordedCancel>, String> {
    let mut cancels = record
        .reconciled
        .as_ref()
        .map(|snap| snap.cancels.clone())
        .unwrap_or_default();
    if confirmed_cancelled.is_zero() {
        if !cancels.is_empty() {
            return Err("binance_reconcile_unexpected_prior_cancel".to_owned());
        }
        return Ok(cancels);
    }
    let cancel_id = format!("binance-cancel-{}", order.order_id);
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
            .ok_or_else(|| "binance_reconcile_invalid_fill_qty".to_owned())?;
        total = total
            .checked_add(qty)
            .ok_or_else(|| "binance_reconcile_qty_overflow".to_owned())?;
    }
    Ok(total)
}

fn decimal_to_qty(value: Decimal, label: &str) -> Result<Qty, String> {
    Qty::parse(&format_plain_decimal(value))
        .map_err(|_| format!("binance_reconcile_invalid_{label}"))
}
