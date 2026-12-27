//! IBKR TWS status, quantity and price checks use exact decimals.
//! The caller supplies order data. This module opens no TWS socket.
use rust_decimal::Decimal;

use crate::core::parse_strict_decimal;

/// Safe integer upper bound (`2^53 - 1`) for `ibapi` interop.
pub const IBKR_MAX_SAFE_INT_QTY: u64 = 9_007_199_254_740_991;

/// Raw IB TWS `OrderStatusKind` mapped without importing `ibapi`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IbkrTwsOrderStatusKind {
    PreSubmitted,
    Submitted,
    PendingCancel,
    Cancelled,
    Filled,
    Other,
}

/// Normalized IB TWS order lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IbkrTwsNormalizedStatus {
    Accepted,
    PartiallyFilled,
    PendingCancel,
    Cancelled,
    Filled,
    Unknown,
}

impl IbkrTwsNormalizedStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Filled | Self::Cancelled)
    }
}

/// Classification of IB TWS async `Error::Notice` codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IbkrTwsNoticeClass {
    /// Code `201` — Order rejected (definitive rejection).
    DefinitiveReject,
    /// Code `100` — Max rate of messages exceeded (acceptance stays `Unknown`!).
    RateLimitedUnknown,
    /// Code `202` — Order canceled acknowledgement.
    CancelAcknowledged,
    /// Codes `399`, `2109`, or any unlisted code — conservatively `Unknown`.
    Unknown,
}

/// Classifies an IB TWS notice code.
pub fn ibkr_classify_tws_notice(code: i32) -> IbkrTwsNoticeClass {
    match code {
        201 => IbkrTwsNoticeClass::DefinitiveReject,
        100 => IbkrTwsNoticeClass::RateLimitedUnknown,
        202 => IbkrTwsNoticeClass::CancelAcknowledged,
        _ => IbkrTwsNoticeClass::Unknown,
    }
}

/// Canonicalizes a non-negative decimal string (`"0010.500"` -> `"10.5"`), rejecting malformed text.
pub fn ibkr_canonical_decimal(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let dec = parse_strict_decimal(trimmed)?;
    Some(dec.normalize().to_string())
}

/// Normalizes TWS status kind using exact `filled > 0` check.
pub fn ibkr_normalize_tws_status(
    kind: IbkrTwsOrderStatusKind,
    filled: Decimal,
) -> IbkrTwsNormalizedStatus {
    match kind {
        IbkrTwsOrderStatusKind::PreSubmitted | IbkrTwsOrderStatusKind::Submitted
            if filled > Decimal::ZERO =>
        {
            IbkrTwsNormalizedStatus::PartiallyFilled
        }
        IbkrTwsOrderStatusKind::PreSubmitted | IbkrTwsOrderStatusKind::Submitted => {
            IbkrTwsNormalizedStatus::Accepted
        }
        IbkrTwsOrderStatusKind::PendingCancel => IbkrTwsNormalizedStatus::PendingCancel,
        IbkrTwsOrderStatusKind::Cancelled => IbkrTwsNormalizedStatus::Cancelled,
        IbkrTwsOrderStatusKind::Filled => IbkrTwsNormalizedStatus::Filled,
        IbkrTwsOrderStatusKind::Other => IbkrTwsNormalizedStatus::Unknown,
    }
}

/// Tracked TWS order state validated by [`ibkr_apply_tws_status_update`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IbkrTwsOrderState {
    pub client_id: i32,
    pub vendor_id: String,
    pub perm_id: Option<i64>,
    pub quantity: Decimal,
    pub status: IbkrTwsNormalizedStatus,
    pub filled: Option<Decimal>,
    pub remaining: Option<Decimal>,
    pub average_fill_price: Option<Decimal>,
}

/// Incoming TWS `OrderStatus` callback payload in exact `Decimal`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IbkrTwsStatusUpdate {
    pub client_id: i32,
    pub order_id: i32,
    pub perm_id: i64,
    pub kind: IbkrTwsOrderStatusKind,
    pub filled: Decimal,
    pub remaining: Decimal,
    pub average_fill_price: Option<Decimal>,
}

/// Applies a TWS `OrderStatus` update enforcing exact conservation, identity binding,
/// monotonic fill progress, and terminal state immutability.
pub fn ibkr_apply_tws_status_update(
    state: &mut IbkrTwsOrderState,
    update: &IbkrTwsStatusUpdate,
) -> Result<(), &'static str> {
    if state.quantity <= Decimal::ZERO
        || update.filled < Decimal::ZERO
        || update.remaining < Decimal::ZERO
    {
        return Err("ibkr_tws_invalid_quantity");
    }
    let accounted = update
        .filled
        .checked_add(update.remaining)
        .ok_or("ibkr_tws_quantity_overflow")?;
    if accounted != state.quantity {
        return Err("ibkr_tws_conservation_mismatch");
    }
    if update.average_fill_price.is_some_and(|p| p < Decimal::ZERO) {
        return Err("ibkr_tws_negative_avg_price");
    }
    if update.kind == IbkrTwsOrderStatusKind::Filled && !update.remaining.is_zero() {
        return Err("ibkr_tws_filled_with_remaining");
    }
    if state.client_id != update.client_id {
        return Err("ibkr_tws_client_id_mismatch");
    }
    let order_id_str = update.order_id.to_string();
    if state.vendor_id != "-1" && state.vendor_id != order_id_str {
        return Err("ibkr_tws_order_id_mismatch");
    }
    if state
        .perm_id
        .is_some_and(|pid| update.perm_id > 0 && pid != update.perm_id)
    {
        return Err("ibkr_tws_perm_id_mismatch");
    }
    let next_status = ibkr_normalize_tws_status(update.kind, update.filled);
    if state.filled.is_some_and(|prev| update.filled < prev) {
        return Err("ibkr_tws_filled_regressed");
    }
    if state.filled.is_some() && state.status.is_terminal() && state.status != next_status {
        return Err("ibkr_tws_terminal_status_changed");
    }
    if update.perm_id > 0 {
        state.perm_id = Some(update.perm_id);
    }
    state.status = next_status;
    state.filled = Some(update.filled);
    state.remaining = Some(update.remaining);
    state.average_fill_price = update.average_fill_price;
    Ok(())
}

/// Pure validation of IB US-equity stock order terms (zero `f64`).
pub fn ibkr_validate_stock_order_terms(
    symbol: &str,
    exchange: &str,
    currency: &str,
    quantity: u64,
    limit_price: Option<Decimal>,
) -> Result<(), &'static str> {
    if symbol.trim().is_empty() || exchange != "SMART" || currency != "USD" {
        return Err("ibkr_unsupported_terms");
    }
    if quantity == 0 || quantity > IBKR_MAX_SAFE_INT_QTY {
        return Err("ibkr_invalid_quantity");
    }
    if let Some(px) = limit_price {
        let max_px = Decimal::from(IBKR_MAX_SAFE_INT_QTY);
        if px <= Decimal::ZERO || px > max_px {
            return Err("ibkr_invalid_price");
        }
    }
    Ok(())
}
