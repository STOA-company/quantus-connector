//! Binance Spot/Linear symbol normalization, client ID rules, and market/position/funding DTOs.
use qb_types::{time::UtcInstant, Currency, Money, Price, Qty};
use rust_decimal::Decimal;

use crate::core::{ConnectorError, Product};

const KNOWN_QUOTE_SUFFIXES: [&str; 10] = [
    "USDT", "USDC", "FDUSD", "BUSD", "USD", "EUR", "TRY", "BRL", "BTC", "ETH",
];

/// Parsed and validated Binance Spot or USDT-settled Linear symbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedBinanceSymbol {
    pub(crate) base: String,
    pub(crate) quote: String,
    pub(crate) native: String,
    pub(crate) canonical: String,
}

/// Validates Binance `newClientOrderId` / `clientAlgoId`: `1..=36` ASCII `[A-Za-z0-9_-]`.
pub fn binance_is_valid_client_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 36
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Formats a `Decimal` as plain fixed-point text without trailing zeros or `-0`.
pub(crate) fn format_plain_decimal(value: Decimal) -> String {
    let norm = value.normalize();
    if norm.is_zero() {
        "0".to_owned()
    } else {
        norm.to_string()
    }
}

/// Parses and validates a canonical Spot (`BTC/USDT`) or Linear (`BTC/USDT:USDT`) symbol.
pub(crate) fn parse_binance_symbol(
    product: Product,
    symbol: &str,
) -> Result<ParsedBinanceSymbol, ConnectorError> {
    let Some((base, rest)) = symbol.split_once('/') else {
        return Err(ConnectorError::unsupported("invalid_binance_symbol"));
    };
    if !is_valid_asset_token(base) {
        return Err(ConnectorError::unsupported("invalid_binance_symbol"));
    }
    let (quote, settle) = match rest.split_once(':') {
        Some((q, s)) => (q, Some(s)),
        None => (rest, None),
    };
    if !is_valid_asset_token(quote) {
        return Err(ConnectorError::unsupported("invalid_binance_symbol"));
    }
    if let Some(settle_ccy) = settle {
        if !is_valid_asset_token(settle_ccy) {
            return Err(ConnectorError::unsupported("invalid_binance_symbol"));
        }
        if settle_ccy != quote {
            return Err(ConnectorError::unsupported(
                "binance_inverse_or_cross_settle_unsupported",
            ));
        }
    }
    match product {
        Product::Spot => {
            if settle.is_some() {
                return Err(ConnectorError::unsupported(
                    "binance_spot_symbol_forbids_settle_suffix",
                ));
            }
            Ok(ParsedBinanceSymbol {
                base: base.to_owned(),
                quote: quote.to_owned(),
                native: format!("{base}{quote}"),
                canonical: format!("{base}/{quote}"),
            })
        }
        Product::Linear => {
            if settle.is_none() {
                return Err(ConnectorError::unsupported(
                    "binance_linear_symbol_requires_settle_suffix",
                ));
            }
            Ok(ParsedBinanceSymbol {
                base: base.to_owned(),
                quote: quote.to_owned(),
                native: format!("{base}{quote}"),
                canonical: format!("{base}/{quote}:{quote}"),
            })
        }
        Product::Future | Product::Option => {
            Err(ConnectorError::unsupported("unsupported_binance_product"))
        }
    }
}

/// Converts a Binance native symbol (`BTCUSDT`) back to canonical Spot or Linear form.
pub(crate) fn from_native_symbol(product: Product, native: &str) -> Option<(String, Currency)> {
    if native.is_empty() || !native.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    for quote in KNOWN_QUOTE_SUFFIXES {
        if let Some(base) = native.strip_suffix(quote) {
            if !base.is_empty() && is_valid_asset_token(base) {
                let currency = Currency::new(quote).ok()?;
                let canonical = match product {
                    Product::Spot => format!("{base}/{quote}"),
                    Product::Linear => format!("{base}/{quote}:{quote}"),
                    Product::Future | Product::Option => return None,
                };
                return Some((canonical, currency));
            }
        }
    }
    None
}

fn is_valid_asset_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 16
        && token
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

/// Single price/quantity level in a Binance order book depth snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinanceOrderBookLevel {
    pub price: Price,
    pub qty: Qty,
}

/// Read-only Binance Spot (`/api/v3/depth`) or Linear (`/fapi/v1/depth`) order book snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinanceOrderBookSnapshot {
    pub symbol: String,
    pub native_symbol: String,
    pub product: Product,
    pub last_update_id: Option<i64>,
    pub bids: Vec<BinanceOrderBookLevel>,
    pub asks: Vec<BinanceOrderBookLevel>,
    pub observed_at: UtcInstant,
}

/// Parsed exchange filter rules from `/api/v3/exchangeInfo` or `/fapi/v1/exchangeInfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinanceExchangeRule {
    pub symbol: String,
    pub native_symbol: String,
    pub base_asset: String,
    pub quote_asset: String,
    pub product: Product,
    pub active: bool,
    pub tick_size: Option<Decimal>,
    pub step_size: Option<Decimal>,
    pub min_qty: Option<Decimal>,
    pub min_notional: Option<Decimal>,
    pub quote_order_qty_allowed: bool,
    pub observed_at: UtcInstant,
}

/// Binance Futures margin mode (`ISOLATED` / `CROSSED`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinanceMarginType {
    Isolated,
    Cross,
}

/// Binance Linear Futures `positionSide` (`BOTH` one-way, or `LONG`/`SHORT` hedge mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinancePositionSide {
    Both,
    Long,
    Short,
}

impl BinancePositionSide {
    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Both => "BOTH",
            Self::Long => "LONG",
            Self::Short => "SHORT",
        }
    }
}

/// Direction of an open Binance Linear perpetual position.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BinancePositionDirection {
    Long,
    Short,
}

/// Open Binance USDT-Linear perpetual position row (`positionAmt != 0`) from `/fapi/v2/positionRisk`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinancePositionSnapshot {
    pub symbol: String,
    pub native_symbol: String,
    pub direction: BinancePositionDirection,
    pub position_side: Option<BinancePositionSide>,
    pub size: Qty,
    pub entry_price: Option<Price>,
    pub unrealized_pnl: Option<Money>,
    pub leverage: Option<Decimal>,
    pub liquidation_price: Option<Price>,
    pub margin_type: Option<BinanceMarginType>,
    pub updated_at_ms: i64,
    pub observed_at: UtcInstant,
}

/// Binance USDT-Linear funding rate snapshot from `GET /fapi/v1/premiumIndex`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinanceFundingRate {
    pub symbol: String,
    pub native_symbol: String,
    pub last_funding_rate: Decimal,
    pub mark_price: Option<Price>,
    pub index_price: Option<Price>,
    pub next_funding_time_ms: i64,
    pub interval_hours: u8,
    pub observed_at: UtcInstant,
}

pub(crate) fn validate_binance_broker_id(id: &str) -> Result<(), ConnectorError> {
    // Reserve "x-", the separator and at least one suffix byte.
    if !(1..=32).contains(&id.len()) || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(ConnectorError::invalid_config("invalid_binance_broker_id"));
    }
    Ok(())
}

/// Compose before fingerprinting and keep the same ID for retries and reconciliation.
pub fn binance_attributed_client_order_id(
    broker_id: Option<&str>,
    base_client_id: &str,
) -> Result<String, ConnectorError> {
    let invalid = || ConnectorError::invalid_config("invalid_binance_client_order_id");
    if !binance_is_valid_client_id(base_client_id) {
        return Err(invalid());
    }
    let Some(id) = broker_id else {
        return Ok(base_client_id.to_owned());
    };
    validate_binance_broker_id(id)?;
    let prefix = format!("x-{id}-");
    let suffix = base_client_id
        .strip_prefix(&prefix)
        .unwrap_or(base_client_id);
    let result = format!("{prefix}{suffix}");
    if suffix.is_empty() || !binance_is_valid_client_id(&result) {
        return Err(invalid());
    }
    Ok(result)
}
