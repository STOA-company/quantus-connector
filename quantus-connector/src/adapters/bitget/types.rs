//! Bitget V2/V3 domain types, symbol normalization, `clientOid` validation, and decimal helpers.
use qb_types::Currency;
use rust_decimal::Decimal;

use crate::{
    core::{ConnectorError, Product},
    order::{OrderSide, OrderType},
};

const KNOWN_QUOTE_SUFFIXES: [&str; 9] = [
    "USDT", "USDC", "BTC", "ETH", "BNB", "FDUSD", "TRY", "EUR", "KRW",
];

/// Parsed and validated Bitget Spot or USDT-settled Linear perpetual symbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedBitgetSymbol {
    pub(crate) base: String,
    pub(crate) quote: String,
    pub(crate) native: String,
    pub(crate) canonical: String,
}

/// Validates Bitget `clientOid`: `^[.A-Za-z0-9:/_-]{1,32}$` (matches Bitget v2/v3 docs).
pub fn bitget_is_valid_client_oid(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'/' | b'_' | b'-'))
}

/// Fixed-point decimal text without trailing fractional zeros or scientific notation.
pub fn bitget_format_plain_decimal(value: Decimal) -> String {
    let normalized = value.normalize();
    if normalized.is_zero() {
        return "0".to_owned();
    }
    normalized.to_string()
}

/// Floors `value` down to an exact integer multiple of positive `step`.
pub fn bitget_floor_to_step(value: Decimal, step: Decimal) -> Option<Decimal> {
    if value < Decimal::ZERO || step <= Decimal::ZERO {
        return None;
    }
    let units = value.checked_div(step)?.trunc();
    units.checked_mul(step).map(|v| v.normalize())
}

/// Parses a canonical Spot (`BTC/USDT`) or USDT Linear (`BTC/USDT:USDT`) symbol.
///
/// In `demo` mode, Linear native symbols use Bitget's simulated prefix `S{base}S{quote}`
/// (`SBTCSUSDT`). Inverse and cross-settled symbols (`settle != quote`) are rejected pre-flight.
pub(crate) fn parse_bitget_symbol(
    product: Product,
    demo: bool,
    symbol: &str,
) -> Result<ParsedBitgetSymbol, ConnectorError> {
    let Some((base, rest)) = symbol.split_once('/') else {
        return Err(ConnectorError::unsupported("invalid_bitget_symbol"));
    };
    if !is_valid_asset_token(base) {
        return Err(ConnectorError::unsupported("invalid_bitget_symbol"));
    }
    let (quote, settle) = match rest.split_once(':') {
        Some((q, s)) => (q, Some(s)),
        None => (rest, None),
    };
    if !is_valid_asset_token(quote) {
        return Err(ConnectorError::unsupported("invalid_bitget_symbol"));
    }
    if let Some(settle_ccy) = settle {
        if !is_valid_asset_token(settle_ccy) {
            return Err(ConnectorError::unsupported("invalid_bitget_symbol"));
        }
        if settle_ccy != quote {
            return Err(ConnectorError::unsupported(
                "bitget_inverse_or_cross_settle_unsupported",
            ));
        }
    }
    build_parsed_symbol(product, demo, base, quote, settle)
}

fn build_parsed_symbol(
    product: Product,
    demo: bool,
    base: &str,
    quote: &str,
    settle: Option<&str>,
) -> Result<ParsedBitgetSymbol, ConnectorError> {
    match product {
        Product::Spot => {
            if settle.is_some() {
                return Err(ConnectorError::unsupported(
                    "bitget_spot_symbol_forbids_settle_suffix",
                ));
            }
            Ok(ParsedBitgetSymbol {
                base: base.to_owned(),
                quote: quote.to_owned(),
                native: format!("{base}{quote}"),
                canonical: format!("{base}/{quote}"),
            })
        }
        Product::Linear => {
            if settle.is_none() {
                return Err(ConnectorError::unsupported(
                    "bitget_linear_symbol_requires_settle_suffix",
                ));
            }
            if quote != "USDT" {
                return Err(ConnectorError::unsupported("bitget_linear_usdt_only"));
            }
            let native = if demo {
                format!("S{base}S{quote}")
            } else {
                format!("{base}{quote}")
            };
            Ok(ParsedBitgetSymbol {
                base: base.to_owned(),
                quote: quote.to_owned(),
                native,
                canonical: format!("{base}/{quote}:{quote}"),
            })
        }
        Product::Future | Product::Option => {
            Err(ConnectorError::unsupported("unsupported_bitget_product"))
        }
    }
}

/// Converts a Bitget native symbol (`BTCUSDT` or demo `SBTCSUSDT`) back to canonical form.
pub(crate) fn from_native_symbol(
    product: Product,
    demo: bool,
    native: &str,
) -> Option<(String, Currency)> {
    if native.is_empty() || !native.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    match product {
        Product::Linear => {
            let (raw_base, quote) = if demo {
                let b = native.strip_suffix("SUSDT")?;
                (b.strip_prefix('S').unwrap_or(b), "USDT")
            } else {
                (native.strip_suffix("USDT")?, "USDT")
            };
            if is_valid_asset_token(raw_base) {
                let currency = Currency::new(quote).ok()?;
                return Some((format!("{raw_base}/{quote}:{quote}"), currency));
            }
            None
        }
        Product::Spot => {
            for quote in KNOWN_QUOTE_SUFFIXES {
                if let Some(base) = native.strip_suffix(quote) {
                    if is_valid_asset_token(base) {
                        let currency = Currency::new(quote).ok()?;
                        return Some((format!("{base}/{quote}"), currency));
                    }
                }
            }
            None
        }
        Product::Future | Product::Option => None,
    }
}

/// Returns Bitget UTA V3 `category` string (`"SPOT"` or `"USDT-FUTURES"`).
pub(crate) fn uta_category(product: Product) -> Result<&'static str, ConnectorError> {
    match product {
        Product::Spot => Ok("SPOT"),
        Product::Linear => Ok("USDT-FUTURES"),
        Product::Future | Product::Option => {
            Err(ConnectorError::unsupported("unsupported_bitget_product"))
        }
    }
}

fn is_valid_asset_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 16
        && token
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Account routing mode for Bitget V2 (Classic) vs V3 (Unified Trading Account).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BitgetAccountMode {
    /// Start on Classic V2; auto-switch this client to UTA V3 on `code == "40085"` (non-demo only).
    #[default]
    ClassicAuto,
    /// Stay strictly on Classic V2; never auto-switch to UTA V3.
    ClassicOnly,
    /// Route directly to UTA V3 endpoints (rejected when `demo == true`).
    UnifiedV3,
}

/// Per-symbol margin mode for Bitget USDT perpetual futures (`crossed` default, or `isolated`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BitgetMarginMode {
    #[default]
    Crossed,
    Isolated,
}

impl BitgetMarginMode {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Crossed => "crossed",
            Self::Isolated => "isolated",
        }
    }

    pub fn parse_wire(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cross" | "crossed" => Some(Self::Crossed),
            "isolated" => Some(Self::Isolated),
            _ => None,
        }
    }
}

/// Optional hedge-mode hold side for `set_leverage` (`long` or `short`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BitgetHoldSide {
    Long,
    Short,
}

impl BitgetHoldSide {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Long => "long",
            Self::Short => "short",
        }
    }
}

/// Linear perpetual position direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BitgetPositionSide {
    Long,
    Short,
}

/// Quantity unit for Bitget orders (Spot market BUY is sized in `QuoteCoin`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BitgetOrderUnit {
    BaseCoin,
    QuoteCoin,
}

impl BitgetOrderUnit {
    pub fn for_order(product: Product, order_type: OrderType, side: OrderSide) -> Self {
        if product == Product::Spot && order_type == OrderType::Market && side == OrderSide::Buy {
            Self::QuoteCoin
        } else {
            Self::BaseCoin
        }
    }

    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::BaseCoin => "baseCoin",
            Self::QuoteCoin => "quoteCoin",
        }
    }
}

/// Protective exit kind for Bitget Classic linear TP/SL plans.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BitgetExitKind {
    TakeProfit,
    StopLoss,
}

impl BitgetExitKind {
    pub fn as_short_str(self) -> &'static str {
        match self {
            Self::TakeProfit => "tp",
            Self::StopLoss => "sl",
        }
    }

    pub fn as_plan_type(self) -> BitgetPlanType {
        match self {
            Self::TakeProfit => BitgetPlanType::ProfitPlan,
            Self::StopLoss => BitgetPlanType::LossPlan,
        }
    }
}

/// Bitget conditional TP/SL `planType` wire value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BitgetPlanType {
    ProfitPlan,
    LossPlan,
    PosProfit,
    PosLoss,
}

impl BitgetPlanType {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::ProfitPlan => "profit_plan",
            Self::LossPlan => "loss_plan",
            Self::PosProfit => "pos_profit",
            Self::PosLoss => "pos_loss",
        }
    }

    pub fn parse_wire(raw: &str) -> Option<Self> {
        match raw {
            "profit_plan" => Some(Self::ProfitPlan),
            "loss_plan" => Some(Self::LossPlan),
            "pos_profit" => Some(Self::PosProfit),
            "pos_loss" => Some(Self::PosLoss),
            _ => None,
        }
    }

    pub fn is_take_profit(self) -> bool {
        matches!(self, Self::ProfitPlan | Self::PosProfit)
    }
}

/// Normalized lifecycle state of a Bitget V2 or UTA V3 order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BitgetExchangeOrderState {
    Live,
    PartiallyFilled,
    Filled,
    Cancelled,
    Rejected,
}

impl BitgetExchangeOrderState {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Filled | Self::Cancelled | Self::Rejected)
    }
}

pub use crate::adapters::bitget::read_types::*;

/// Computes unprotected protective exit quantity delta (`floor_step(cum_filled - protected, step)`),
/// returning `None` when inputs are invalid or no positive delta remains.
pub fn bitget_unprotected_exit_delta(
    cumulative_filled_qty: Decimal,
    already_protected_qty: Decimal,
    lot_step: Decimal,
) -> Option<Decimal> {
    if cumulative_filled_qty <= Decimal::ZERO || already_protected_qty < Decimal::ZERO {
        return None;
    }
    let remaining = cumulative_filled_qty.checked_sub(already_protected_qty)?;
    if remaining <= Decimal::ZERO {
        return None;
    }
    bitget_floor_to_step(remaining, lot_step).filter(|qty| *qty > Decimal::ZERO)
}
