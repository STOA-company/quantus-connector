//! Pure exact-Decimal conservation evaluator for Bybit V5 order + execution list reconciliation.
use std::collections::BTreeMap;

use qb_types::{time::UtcInstant, Observed, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::bybit::{
        read_order_parse::ParsedBybitFill,
        types::{
            from_native_symbol, BybitExchangeOrderState, BybitMarketUnit, BybitOrderStatusSnapshot,
        },
    },
    core::{parse_strict_decimal, Product},
    order::{LedgerRecord, LedgerState, OrderSide, OrderType},
    reconcile::{ReconcileSnapshot, ReconcileStatus, RecordedCancel, RecordedFill},
};

pub(crate) fn evaluate_bybit_reconcile(
    account_id: &str,
    product: Product,
    record: &LedgerRecord,
    order: &BybitOrderStatusSnapshot,
    fills_raw: &[ParsedBybitFill],
    pages_fetched: usize,
    last_observed_at: UtcInstant,
) -> Observed<ReconcileSnapshot> {
    match evaluate_inner(
        account_id,
        product,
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

fn evaluate_inner(
    account_id: &str,
    product: Product,
    record: &LedgerRecord,
    order: &BybitOrderStatusSnapshot,
    fills_raw: &[ParsedBybitFill],
    pages_fetched: usize,
    last_observed_at: UtcInstant,
) -> Result<ReconcileSnapshot, String> {
    let (accepted_dec, cum_exec_dec) =
        validate_order_against_record(account_id, product, record, order)?;
    let fills = collect_deduped_fills(record, order, fills_raw)?;
    let cumulative_filled = sum_fill_quantities(&fills)?;
    if cumulative_filled != cum_exec_dec {
        return Err("bybit_reconcile_fills_mismatch_cum_exec_qty".to_owned());
    }
    if cumulative_filled > accepted_dec {
        return Err("bybit_reconcile_overfill".to_owned());
    }
    let (open_remaining, confirmed_cancelled, status) =
        classify_state_quantities(order.state, accepted_dec, cumulative_filled)?;
    let accounted = cumulative_filled
        .checked_add(confirmed_cancelled)
        .and_then(|sum| sum.checked_add(open_remaining))
        .ok_or_else(|| "bybit_reconcile_qty_overflow".to_owned())?;
    if accounted != accepted_dec {
        return Err("bybit_reconcile_conservation_mismatch".to_owned());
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
    order: &BybitOrderStatusSnapshot,
) -> Result<(Decimal, Decimal), String> {
    if record.intent_key.account_id != account_id {
        return Err("bybit_reconcile_account_mismatch".to_owned());
    }
    if record.intent_key.instrument_id != order.symbol {
        return Err("bybit_reconcile_symbol_mismatch".to_owned());
    }
    if record.intent_key.side != order.side {
        return Err("bybit_reconcile_side_mismatch".to_owned());
    }
    if !record.client_order_id.is_empty()
        && order.order_link_id.as_deref() != Some(record.client_order_id.as_str())
    {
        return Err("bybit_reconcile_order_link_id_mismatch".to_owned());
    }
    if let Some(prior_vendor) = prior_record_vendor_id(record) {
        if prior_vendor != order.order_id {
            return Err("bybit_reconcile_order_id_mismatch".to_owned());
        }
    }
    if is_unit_ambiguous_spot_quote_market(product, order) {
        return Err("bybit_reconcile_quote_coin_unit_ambiguous".to_owned());
    }
    let (_, quote_ccy) = from_native_symbol(product, &order.native_symbol)
        .ok_or_else(|| "bybit_reconcile_invalid_symbol".to_owned())?;
    if quote_ccy != record.order_currency {
        return Err("bybit_reconcile_currency_mismatch".to_owned());
    }
    let requested_qty = parse_strict_decimal(&record.requested_qty.value())
        .filter(|val| *val > Decimal::ZERO)
        .ok_or_else(|| "bybit_reconcile_corrupt_ledger_requested_qty".to_owned())?;
    let accepted_dec = parse_strict_decimal(&order.qty.value())
        .filter(|val| *val > Decimal::ZERO)
        .ok_or_else(|| "bybit_reconcile_invalid_accepted_qty".to_owned())?;
    if accepted_dec > requested_qty {
        return Err("bybit_reconcile_accepted_qty_exceeds_intent".to_owned());
    }
    if let Some(prev) = &record.reconciled {
        let prev_accepted = parse_strict_decimal(&prev.accepted_qty.value())
            .ok_or_else(|| "bybit_reconcile_corrupt_ledger_accepted_qty".to_owned())?;
        if accepted_dec != prev_accepted {
            return Err("bybit_reconcile_accepted_qty_mismatch".to_owned());
        }
    }
    let cum_exec_dec = parse_strict_decimal(&order.cum_exec_qty.value())
        .filter(|val| *val >= Decimal::ZERO)
        .ok_or_else(|| "bybit_reconcile_invalid_cum_exec_qty".to_owned())?;
    Ok((accepted_dec, cum_exec_dec))
}

fn is_unit_ambiguous_spot_quote_market(product: Product, order: &BybitOrderStatusSnapshot) -> bool {
    if product != Product::Spot || order.order_type != OrderType::Market {
        return false;
    }
    match order.market_unit {
        Some(BybitMarketUnit::QuoteCoin) => true,
        Some(BybitMarketUnit::BaseCoin) => false,
        None => order.side == OrderSide::Buy,
    }
}

fn collect_deduped_fills(
    record: &LedgerRecord,
    order: &BybitOrderStatusSnapshot,
    fills_raw: &[ParsedBybitFill],
) -> Result<BTreeMap<String, RecordedFill>, String> {
    let mut fills = record
        .reconciled
        .as_ref()
        .map(|snap| snap.fills.clone())
        .unwrap_or_default();
    for item in fills_raw {
        if item.native_symbol != order.native_symbol {
            return Err("bybit_reconcile_fill_symbol_mismatch".to_owned());
        }
        if item.order_id != order.order_id {
            return Err("bybit_reconcile_fill_order_id_mismatch".to_owned());
        }
        if let Some(link_id) = &item.order_link_id {
            if !record.client_order_id.is_empty() && link_id != &record.client_order_id {
                return Err("bybit_reconcile_fill_order_link_id_mismatch".to_owned());
            }
        }
        if item.fill.price.currency() != &record.order_currency {
            return Err("bybit_reconcile_fill_currency_mismatch".to_owned());
        }
        if let Some(existing) = fills.get(&item.fill.execution_id) {
            if existing != &item.fill {
                return Err("bybit_reconcile_conflicting_duplicate_fill".to_owned());
            }
        } else {
            fills.insert(item.fill.execution_id.clone(), item.fill.clone());
        }
    }
    Ok(fills)
}

fn classify_state_quantities(
    state: BybitExchangeOrderState,
    accepted: Decimal,
    filled: Decimal,
) -> Result<(Decimal, Decimal, ReconcileStatus), String> {
    match state {
        BybitExchangeOrderState::New | BybitExchangeOrderState::Untriggered => {
            let remaining = accepted
                .checked_sub(filled)
                .ok_or_else(|| "bybit_reconcile_qty_underflow".to_owned())?;
            if remaining <= Decimal::ZERO {
                return Err("bybit_reconcile_open_state_zero_remaining".to_owned());
            }
            Ok((remaining, Decimal::ZERO, ReconcileStatus::Open))
        }
        BybitExchangeOrderState::PartiallyFilled => {
            if filled <= Decimal::ZERO {
                return Err("bybit_reconcile_partial_state_zero_fills".to_owned());
            }
            let remaining = accepted
                .checked_sub(filled)
                .ok_or_else(|| "bybit_reconcile_qty_underflow".to_owned())?;
            if remaining <= Decimal::ZERO {
                return Err("bybit_reconcile_open_state_zero_remaining".to_owned());
            }
            Ok((remaining, Decimal::ZERO, ReconcileStatus::Open))
        }
        BybitExchangeOrderState::Filled => {
            if filled != accepted {
                return Err("bybit_reconcile_filled_state_qty_mismatch".to_owned());
            }
            Ok((Decimal::ZERO, Decimal::ZERO, ReconcileStatus::Closed))
        }
        BybitExchangeOrderState::Rejected => {
            if !filled.is_zero() {
                return Err("bybit_reconcile_rejected_order_has_fills".to_owned());
            }
            Ok((Decimal::ZERO, accepted, ReconcileStatus::Closed))
        }
        BybitExchangeOrderState::Cancelled
        | BybitExchangeOrderState::PartiallyFilledCanceled
        | BybitExchangeOrderState::Deactivated => {
            let cancelled = accepted
                .checked_sub(filled)
                .ok_or_else(|| "bybit_reconcile_qty_underflow".to_owned())?;
            Ok((Decimal::ZERO, cancelled, ReconcileStatus::Closed))
        }
    }
}

fn build_cancel_map(
    record: &LedgerRecord,
    order: &BybitOrderStatusSnapshot,
    confirmed_cancelled: Decimal,
) -> Result<BTreeMap<String, RecordedCancel>, String> {
    let mut cancels = record
        .reconciled
        .as_ref()
        .map(|snap| snap.cancels.clone())
        .unwrap_or_default();
    if confirmed_cancelled.is_zero() {
        if !cancels.is_empty() {
            return Err("bybit_reconcile_unexpected_prior_cancel".to_owned());
        }
        return Ok(cancels);
    }
    let cancel_id = format!("bybit-cancel-{}", order.order_id);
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
            .ok_or_else(|| "bybit_reconcile_invalid_fill_qty".to_owned())?;
        total = total
            .checked_add(qty)
            .ok_or_else(|| "bybit_reconcile_qty_overflow".to_owned())?;
    }
    Ok(total)
}

fn decimal_to_qty(value: Decimal, label: &str) -> Result<Qty, String> {
    Qty::parse(&value.normalize().to_string())
        .map_err(|_| format!("bybit_reconcile_invalid_{label}"))
}
