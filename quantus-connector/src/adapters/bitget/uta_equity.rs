//! Opt-in isolated-margin equity helper for Bitget UTA V3 positions.
//!
//! UTA `assets[].equity` leaves out margin locked in isolated positions. This helper returns the
//! missing amount; it never changes a balance snapshot.
use std::collections::BTreeSet;

use qb_types::{Currency, Money, Observed};
use rust_decimal::Decimal;

use crate::{
    adapters::bitget::types::{BitgetMarginMode, BitgetPositionSide, BitgetPositionSnapshot},
    core::parse_strict_decimal,
};

/// Returns `sum(position_balance + unrealized_pnl)` over open isolated positions, in `margin_coin`.
///
/// Add the result once to the UTA `equity` of `margin_coin`. Crossed positions add nothing because
/// their margin and PnL are already part of `equity`. Classic V2 positions carry no
/// `position_balance`, so an isolated one is `Unknown` instead of being counted twice.
///
/// Any missing margin mode, balance, PnL or coin, a negative balance, a currency mismatch, a
/// repeated position, or inexact arithmetic returns `Unknown`, never a smaller number.
pub fn bitget_uta_isolated_equity_delta(
    positions: &[BitgetPositionSnapshot],
    margin_coin: &Currency,
) -> Observed<Money> {
    match sum_isolated(positions, margin_coin) {
        Ok(delta) => Observed::Known(delta),
        Err(reason) => Observed::Unknown {
            reason: reason.to_owned(),
        },
    }
}

fn sum_isolated(
    positions: &[BitgetPositionSnapshot],
    margin_coin: &Currency,
) -> Result<Money, &'static str> {
    let mut total =
        Money::parse("0", margin_coin.clone()).map_err(|_| "bitget_uta_equity_invalid_coin")?;
    let mut seen = BTreeSet::new();
    for pos in positions {
        let size = parse_strict_decimal(&pos.size.value())
            .filter(|size| *size >= Decimal::ZERO)
            .ok_or("bitget_uta_equity_invalid_size")?;
        if size.is_zero() {
            continue;
        }
        if !seen.insert((pos.symbol.as_str(), pos.side == BitgetPositionSide::Long)) {
            return Err("bitget_uta_equity_duplicate_position");
        }
        match pos.margin_mode {
            Some(BitgetMarginMode::Crossed) => {}
            Some(BitgetMarginMode::Isolated) => {
                total = add_isolated(&total, pos, margin_coin)?;
            }
            None => return Err("bitget_uta_equity_missing_margin_mode"),
        }
    }
    Ok(total)
}

fn add_isolated(
    total: &Money,
    pos: &BitgetPositionSnapshot,
    margin_coin: &Currency,
) -> Result<Money, &'static str> {
    let coin = pos
        .margin_coin
        .as_ref()
        .ok_or("bitget_uta_equity_missing_margin_coin")?;
    let balance = pos
        .position_balance
        .as_ref()
        .ok_or("bitget_uta_equity_missing_position_balance")?;
    let pnl = pos
        .unrealized_pnl
        .as_ref()
        .ok_or("bitget_uta_equity_missing_unrealized_pnl")?;
    if [coin, balance.currency(), pnl.currency()]
        .iter()
        .any(|found| *found != margin_coin)
    {
        return Err("bitget_uta_equity_currency_mismatch");
    }
    if balance.is_negative() {
        return Err("bitget_uta_equity_negative_position_balance");
    }
    // `Money` addition is exact: it errors instead of rounding or overflowing.
    total
        .checked_add(balance)
        .and_then(|sum| sum.checked_add(pnl))
        .map_err(|_| "bitget_uta_equity_overflow")
}

#[cfg(test)]
#[path = "uta_equity_tests.rs"]
mod tests;
