//! Toss Securities domain DTOs for US funding snapshots, positions, open orders, and reconciliation.
use qb_types::{time::UtcInstant, Currency, Money, Price};
use rust_decimal::Decimal;

use crate::{
    core::{parse_strict_decimal, Market, Venue},
    order::{IntentKey, OrderSide},
};

/// Verified US pilot funding snapshot: USD/KRW buying power plus positive USD/KRW exchange rate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TossFundingSnapshot {
    pub provider: Venue,
    pub market: Market,
    pub usd_buying_power: Money,
    pub krw_buying_power: Money,
    pub usd_krw_rate: Decimal,
    pub observed_at: UtcInstant,
}

/// Verified Toss equity position row preserving floored whole shares and exact US fractional quantities.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TossPositionSnapshot {
    pub provider: Venue,
    pub symbol: String,
    pub name: String,
    pub market: Market,
    pub currency: Currency,
    pub quantity: u64,
    pub sellable: u64,
    pub quantity_exact: Option<Decimal>,
    pub sellable_exact: Option<Decimal>,
    pub average_price: Price,
    pub last_price: Price,
    pub market_value: Money,
    pub observed_at: UtcInstant,
}

/// Canonical Toss order status mapped from vendor wire states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TossOrderStatus {
    Open,
    Partial,
    Filled,
    Cancelled,
    Rejected,
    Unknown,
}

/// Observed Toss order row parsed from `/api/v1/orders`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TossOrderSnapshot {
    pub provider: Venue,
    pub order_id: String,
    pub client_order_id: Option<String>,
    pub symbol: String,
    pub market: Market,
    pub quantity: Option<Decimal>,
    pub order_amount: Option<Decimal>,
    pub filled: Decimal,
    pub cancelled: Option<Decimal>,
    pub remaining: Option<Decimal>,
    pub status: TossOrderStatus,
    pub observed_at: UtcInstant,
}

/// Crate-internal Toss order row pairing the public [`TossOrderSnapshot`] with parsed wire side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TossOrderRecord {
    pub(crate) snapshot: TossOrderSnapshot,
    pub(crate) side: Option<OrderSide>,
}

/// Target order descriptor for read-only Toss reconciliation against [`crate::OrderLedgerPort`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TossReconcileTarget {
    pub intent_key: IntentKey,
    pub symbol: String,
    pub order_id: Option<String>,
}

impl TossReconcileTarget {
    pub fn new(intent_key: IntentKey, symbol: impl Into<String>) -> Self {
        Self {
            intent_key,
            symbol: symbol.into(),
            order_id: None,
        }
    }

    pub fn with_order_id(mut self, order_id: impl Into<String>) -> Self {
        self.order_id = Some(order_id.into());
        self
    }
}

/// Maps Toss vendor order status strings into [`TossOrderStatus`].
pub fn parse_toss_order_status(raw: &str) -> TossOrderStatus {
    match raw {
        "PENDING" | "OPEN" => TossOrderStatus::Open,
        "PARTIAL_FILLED" | "PARTIALLY_FILLED" => TossOrderStatus::Partial,
        "FILLED" => TossOrderStatus::Filled,
        "CANCELED" | "CANCELLED" => TossOrderStatus::Cancelled,
        "REJECTED" => TossOrderStatus::Rejected,
        _ => TossOrderStatus::Unknown,
    }
}

/// Formats a normalized `Decimal` without `-0` or trailing zeros.
pub(crate) fn format_toss_decimal(value: Decimal) -> String {
    let norm = value.normalize();
    if norm.is_zero() {
        "0".to_owned()
    } else {
        norm.to_string()
    }
}

/// Parses a strict non-negative decimal string, requiring whole integers when `market == Market::Kr`.
pub(crate) fn parse_market_non_negative_qty(
    market: Market,
    text: &str,
    label: &str,
) -> Result<Decimal, String> {
    let dec = parse_strict_decimal(text).ok_or_else(|| format!("toss_invalid_{label}"))?;
    if dec < Decimal::ZERO {
        return Err(format!("toss_negative_{label}"));
    }
    if market == Market::Kr && (!dec.fract().is_zero() || u64::try_from(dec.trunc()).is_err()) {
        return Err(format!("toss_kr_non_integer_{label}"));
    }
    Ok(dec)
}

/// Floors a non-negative `Decimal` into `u64` without floating-point conversion.
pub(crate) fn floor_non_negative_u64(value: Decimal, label: &str) -> Result<u64, String> {
    if value < Decimal::ZERO {
        return Err(format!("toss_negative_{label}"));
    }
    let floored = value.floor();
    u64::try_from(floored).map_err(|_| format!("toss_overflow_{label}"))
}
