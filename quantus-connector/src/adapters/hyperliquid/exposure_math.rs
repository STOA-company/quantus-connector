//! Pure worst-case position arithmetic over signed pending quantities.
//!
//! Every pending order may fill fully, partly, or not at all, in any order. The position then always
//! stays inside `[lower, upper]`, so the coin's gross notional peaks at one of the two ends.
use rust_decimal::Decimal;

use crate::{
    adapters::hyperliquid::{errors::HlError, order_evidence::HlReduceOnlyOpenSz},
    order::OrderSide,
};

/// Pending base quantities of one coin, split by side and by whether the exchange lets the order
/// carry the position through zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PendingSides {
    buy: Decimal,
    sell: Decimal,
    reduce_buy: Decimal,
    reduce_sell: Decimal,
    worst_px: Decimal,
}

impl PendingSides {
    pub(crate) fn add(
        &mut self,
        side: OrderSide,
        reduce_only: bool,
        qty: Decimal,
        worst_px: Decimal,
    ) -> Result<(), HlError> {
        if qty <= Decimal::ZERO {
            return Ok(());
        }
        let slot = match (side, reduce_only) {
            (OrderSide::Buy, false) => &mut self.buy,
            (OrderSide::Sell, false) => &mut self.sell,
            (OrderSide::Buy, true) => &mut self.reduce_buy,
            (OrderSide::Sell, true) => &mut self.reduce_sell,
        };
        *slot = slot.checked_add(qty).ok_or_else(overflow)?;
        self.worst_px = self.worst_px.max(worst_px);
        Ok(())
    }

    /// Adds reduce-only orders listed by the exchange. Their price is left out: they only shrink the
    /// position, so a far-away stop limit must not raise the value of the opening orders.
    pub(crate) fn add_resting_reduce_only(
        &mut self,
        resting: HlReduceOnlyOpenSz,
    ) -> Result<(), HlError> {
        self.add(OrderSide::Buy, true, resting.buy, Decimal::ZERO)?;
        self.add(OrderSide::Sell, true, resting.sell, Decimal::ZERO)
    }

    /// Notional the pending orders can add on top of a known `position`, which is valued at
    /// `ref_px` before and at the worst pending price after.
    pub(crate) fn added_to(self, position: Decimal, ref_px: Decimal) -> Result<Decimal, HlError> {
        if self.buy.is_zero() && self.sell.is_zero() {
            return Ok(Decimal::ZERO);
        }
        let mut lower = position;
        let mut upper = position;
        // Reduce-only orders can bring the position to zero, never through it.
        if position > Decimal::ZERO {
            lower = position
                .checked_sub(self.reduce_sell)
                .ok_or_else(overflow)?
                .max(Decimal::ZERO);
        } else {
            upper = position
                .checked_add(self.reduce_buy)
                .ok_or_else(overflow)?
                .min(Decimal::ZERO);
        }
        lower = lower.checked_sub(self.sell).ok_or_else(overflow)?;
        upper = upper.checked_add(self.buy).ok_or_else(overflow)?;
        // `position` itself stays reachable: pending orders may also not fill at all.
        let reach = lower.abs().max(upper.abs()).max(position.abs());
        let after = notional(reach, self.worst_px.max(ref_px))?;
        let before = notional(position.abs(), ref_px)?;
        Ok(after
            .checked_sub(before)
            .ok_or_else(overflow)?
            .max(Decimal::ZERO))
    }

    /// Upper bound of the added notional when the starting position is not known: no quantity is
    /// netted against an assumed opposite position.
    pub(crate) fn added_without_netting(self) -> Result<Decimal, HlError> {
        notional(self.buy.max(self.sell), self.worst_px)
    }
}

pub(crate) fn notional(qty: Decimal, px: Decimal) -> Result<Decimal, HlError> {
    qty.checked_mul(px).ok_or_else(overflow)
}

pub(crate) fn overflow() -> HlError {
    HlError::leverage_limit("hl_gross_notional_overflow")
}
