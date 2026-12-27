//! Pure exact-Decimal conservation evaluator for DigitalX order + `myTrades` reconciliation.
use std::collections::BTreeMap;

use qb_types::Observed;
use rust_decimal::Decimal;

use crate::adapters::digitalx::types::{
    DigitalXMyTrade, DigitalXOrderSnapshot, DigitalXOrderStatus,
};

/// Verified exact-Decimal reconciliation outcome for a DigitalX spot order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigitalXReconcileReport {
    pub order_id: String,
    pub symbol: String,
    pub status: DigitalXOrderStatus,
    pub is_closed: bool,
    pub amount_base: Option<Decimal>,
    pub amount_quote: Option<Decimal>,
    pub cumulative_filled_base: Decimal,
    pub confirmed_canceled_base: Option<Decimal>,
    pub open_remaining_base: Option<Decimal>,
    pub cost_quote: Option<Decimal>,
    pub matched_trades: Vec<DigitalXMyTrade>,
}

/// Evaluates conservation across a fetched DigitalX order snapshot and `myTrades` rows.
///
/// - Deduplicates trades by `trade_id`; conflicting duplicate IDs return `Observed::Unknown`.
/// - Verifies `sum(trade.qty) == order.filled_base` (never turns IOC remainder into fills).
/// - For base-sized orders, checks `filled + canceled + open_remaining == amount_base`.
/// - For quote-budget buys (`amount_base == None`), checks `cost_quote <= amount_quote`.
pub fn evaluate_digitalx_reconcile(
    order: &DigitalXOrderSnapshot,
    trades: &[DigitalXMyTrade],
) -> Observed<DigitalXReconcileReport> {
    match evaluate_inner(order, trades) {
        Ok(report) => Observed::Known(report),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn verify_trade(order: &DigitalXOrderSnapshot, trade: &DigitalXMyTrade) -> Result<(), String> {
    if trade.symbol != order.symbol {
        return Err("digitalx_reconcile_trade_symbol_mismatch".to_owned());
    }
    if trade.side.zip(order.side).is_some_and(|(a, b)| a != b) {
        return Err("digitalx_reconcile_trade_side_mismatch".to_owned());
    }
    if trade.qty <= Decimal::ZERO || trade.price <= Decimal::ZERO {
        return Err("digitalx_reconcile_non_positive_trade".to_owned());
    }
    Ok(())
}

fn evaluate_inner(
    order: &DigitalXOrderSnapshot,
    trades: &[DigitalXMyTrade],
) -> Result<DigitalXReconcileReport, String> {
    if order.status == DigitalXOrderStatus::Unknown {
        return Err("digitalx_reconcile_unknown_order_status".to_owned());
    }
    if order.filled_base < Decimal::ZERO {
        return Err("digitalx_reconcile_negative_filled".to_owned());
    }
    let mut dedup: BTreeMap<String, DigitalXMyTrade> = BTreeMap::new();
    for trade in trades {
        if trade.order_id != order.order_id {
            continue;
        }
        verify_trade(order, trade)?;
        if let Some(existing) = dedup.get(&trade.trade_id) {
            if existing != trade {
                return Err("digitalx_reconcile_conflicting_duplicate_trade".to_owned());
            }
        } else {
            dedup.insert(trade.trade_id.clone(), trade.clone());
        }
    }
    let mut trade_sum = Decimal::ZERO;
    for trade in dedup.values() {
        trade_sum = trade_sum
            .checked_add(trade.qty)
            .ok_or_else(|| "digitalx_reconcile_qty_overflow".to_owned())?;
    }
    if trade_sum != order.filled_base {
        return Err("digitalx_reconcile_trade_sum_mismatch".to_owned());
    }
    let is_closed = order.status.is_terminal();
    let (confirmed_canceled_base, open_remaining_base) = match order.amount_base {
        Some(accepted) => {
            if order.filled_base > accepted {
                return Err("digitalx_reconcile_overfill".to_owned());
            }
            let diff = accepted
                .checked_sub(order.filled_base)
                .ok_or_else(|| "digitalx_reconcile_qty_underflow".to_owned())?;
            if is_closed {
                if order.status == DigitalXOrderStatus::Filled && !diff.is_zero() {
                    return Err("digitalx_reconcile_filled_with_remainder".to_owned());
                }
                (Some(diff), Some(Decimal::ZERO))
            } else {
                (Some(Decimal::ZERO), Some(diff))
            }
        }
        None => {
            let budget = order
                .amount_quote
                .ok_or_else(|| "digitalx_reconcile_missing_amount".to_owned())?;
            match order.cost_quote {
                Some(cost) if cost < Decimal::ZERO || cost > budget => {
                    return Err("digitalx_reconcile_quote_cost_out_of_bounds".to_owned());
                }
                // Coins were bought, so an absent cost cannot prove the budget was respected.
                None if order.filled_base > Decimal::ZERO => {
                    return Err("digitalx_reconcile_missing_quote_cost".to_owned());
                }
                Some(_) | None => {}
            }
            (None, if is_closed { Some(Decimal::ZERO) } else { None })
        }
    };
    Ok(DigitalXReconcileReport {
        order_id: order.order_id.clone(),
        symbol: order.symbol.clone(),
        status: order.status,
        is_closed,
        amount_base: order.amount_base,
        amount_quote: order.amount_quote,
        cumulative_filled_base: order.filled_base,
        confirmed_canceled_base,
        open_remaining_base,
        cost_quote: order.cost_quote,
        matched_trades: dedup.into_values().collect(),
    })
}
