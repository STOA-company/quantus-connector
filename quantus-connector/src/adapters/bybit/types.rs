//! Bybit V5 domain types, symbol normalization, and identifier validation.
use qb_types::{time::UtcInstant, Currency, Money, Price, Qty};
use rust_decimal::Decimal;

use crate::{
    core::{ConnectorError, Product},
    order::{IntentKey, OrderSide, OrderType},
};

const KNOWN_QUOTE_SUFFIXES: [&str; 9] = [
    "USDT", "USDC", "USD", "EUR", "TRY", "BRL", "DAI", "BTC", "ETH",
];

/// Parsed and validated Bybit V5 Spot or USDT-settled Linear symbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedBybitSymbol {
    pub(crate) base: String,
    pub(crate) quote: String,
    pub(crate) native: String,
    pub(crate) canonical: String,
}

/// Validates Bybit `orderLinkId`: `1..=36` ASCII `[A-Za-z0-9_-]`.
pub(crate) fn is_valid_order_link_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 36
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// Parses and validates a canonical Spot (`BTC/USDT`) or Linear (`BTC/USDT:USDT`) symbol.
///
/// Rejects inverse and cross-settled symbols (`BTC/USD:BTC`, `settle != quote`) before network I/O.
pub(crate) fn parse_bybit_symbol(
    product: Product,
    symbol: &str,
) -> Result<ParsedBybitSymbol, ConnectorError> {
    let Some((base, rest)) = symbol.split_once('/') else {
        return Err(ConnectorError::unsupported("invalid_bybit_symbol"));
    };
    if !is_valid_asset_token(base) {
        return Err(ConnectorError::unsupported("invalid_bybit_symbol"));
    }
    let (quote, settle) = match rest.split_once(':') {
        Some((q, s)) => (q, Some(s)),
        None => (rest, None),
    };
    if !is_valid_asset_token(quote) {
        return Err(ConnectorError::unsupported("invalid_bybit_symbol"));
    }
    if let Some(settle_ccy) = settle {
        if !is_valid_asset_token(settle_ccy) {
            return Err(ConnectorError::unsupported("invalid_bybit_symbol"));
        }
        if settle_ccy != quote {
            return Err(ConnectorError::unsupported(
                "bybit_inverse_or_cross_settle_unsupported",
            ));
        }
    }
    match product {
        Product::Spot => {
            if settle.is_some() {
                return Err(ConnectorError::unsupported(
                    "bybit_spot_symbol_forbids_settle_suffix",
                ));
            }
            Ok(ParsedBybitSymbol {
                base: base.to_owned(),
                quote: quote.to_owned(),
                native: format!("{base}{quote}"),
                canonical: format!("{base}/{quote}"),
            })
        }
        Product::Linear => {
            if settle.is_none() {
                return Err(ConnectorError::unsupported(
                    "bybit_linear_symbol_requires_settle_suffix",
                ));
            }
            if quote != "USDT" {
                return Err(ConnectorError::unsupported("bybit_linear_usdt_only"));
            }
            Ok(ParsedBybitSymbol {
                base: base.to_owned(),
                quote: quote.to_owned(),
                native: format!("{base}{quote}"),
                canonical: format!("{base}/{quote}:{quote}"),
            })
        }
        Product::Future | Product::Option => {
            Err(ConnectorError::unsupported("unsupported_bybit_product"))
        }
    }
}

/// Converts a Bybit native symbol (`BTCUSDT`) back to canonical Spot or USDT-Linear form.
pub(crate) fn from_native_symbol(product: Product, native: &str) -> Option<(String, Currency)> {
    if native.is_empty() || !native.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let quotes: &[&str] = match product {
        Product::Spot => &KNOWN_QUOTE_SUFFIXES,
        Product::Linear => &["USDT"],
        Product::Future | Product::Option => return None,
    };
    for quote in quotes {
        if let Some(base) = native.strip_suffix(quote) {
            if !base.is_empty() && is_valid_asset_token(base) {
                let currency = Currency::new(*quote).ok()?;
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

pub(crate) fn product_category(product: Product) -> Result<&'static str, ConnectorError> {
    match product {
        Product::Spot => Ok("spot"),
        Product::Linear => Ok("linear"),
        Product::Future | Product::Option => {
            Err(ConnectorError::unsupported("unsupported_bybit_product"))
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

/// Normalized account-level margin mode from `GET /v5/account/info`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BybitMarginMode {
    Isolated,
    Cross,
    Portfolio,
}

impl BybitMarginMode {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Isolated => "ISOLATED_MARGIN",
            Self::Cross => "REGULAR_MARGIN",
            Self::Portfolio => "PORTFOLIO_MARGIN",
        }
    }
}

/// Measured UTA account configuration snapshot from `GET /v5/account/info`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BybitAccountConfig {
    pub unified_margin_status: String,
    pub raw_margin_mode: String,
    pub margin_mode: Option<BybitMarginMode>,
    pub observed_at: UtcInstant,
}

/// Linear perpetual position direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BybitPositionSide {
    Long,
    Short,
}

/// Open USDT-linear perpetual position row (`size != 0`) using account-level `margin_mode`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BybitPositionSnapshot {
    pub symbol: String,
    pub native_symbol: String,
    pub side: BybitPositionSide,
    pub size: Qty,
    pub avg_price: Option<Price>,
    pub unrealised_pnl: Option<Money>,
    pub leverage: Option<Decimal>,
    pub liq_price: Option<Price>,
    pub margin_mode: Option<BybitMarginMode>,
    pub updated_at_ms: i64,
    pub observed_at: UtcInstant,
}

/// Non-zero position row outside the USDT-linear scope (USDC linear or inverse).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BybitExposurePosition {
    pub category: String,
    pub settle_coin: Option<String>,
    pub native_symbol: String,
    pub side: Option<String>,
    pub size: Qty,
}

/// Open order row outside the USDT-linear scope (USDC linear or inverse).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BybitExposureOrder {
    pub category: String,
    pub settle_coin: Option<String>,
    pub order_id: String,
    pub order_link_id: Option<String>,
    pub native_symbol: String,
    pub order_status: Option<String>,
}

/// Complete snapshot of USDC-linear and inverse open positions and open orders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BybitOtherAccountExposure {
    pub positions: Vec<BybitExposurePosition>,
    pub orders: Vec<BybitExposureOrder>,
    pub observed_at: UtcInstant,
}

/// Placeholder response type for `bybit_funding_rate` (explicitly unsupported in baseline).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BybitFundingRate {
    pub symbol: String,
    pub rate: Decimal,
    pub observed_at: UtcInstant,
}

/// Quantity unit for Bybit V5 Spot market orders (`marketUnit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BybitMarketUnit {
    BaseCoin,
    QuoteCoin,
}

impl BybitMarketUnit {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::BaseCoin => "baseCoin",
            Self::QuoteCoin => "quoteCoin",
        }
    }
}

/// Exchange-reported lifecycle state of a Bybit V5 order (`orderStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BybitExchangeOrderState {
    New,
    PartiallyFilled,
    Untriggered,
    Filled,
    Cancelled,
    PartiallyFilledCanceled,
    Rejected,
    Deactivated,
}

/// Lookup identifier for Bybit `GET /v5/order/realtime` -> `GET /v5/order/history`.
///
/// Exactly one of `order_id` or `order_link_id` must be provided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BybitOrderLookup {
    pub symbol: String,
    pub order_id: Option<String>,
    pub order_link_id: Option<String>,
}

impl BybitOrderLookup {
    pub fn by_order_id(symbol: impl Into<String>, order_id: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            order_id: Some(order_id.into()),
            order_link_id: None,
        }
    }

    pub fn by_order_link_id(symbol: impl Into<String>, order_link_id: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            order_id: None,
            order_link_id: Some(order_link_id.into()),
        }
    }
}

/// Read-only snapshot of a Bybit V5 order from `/v5/order/realtime` or `/v5/order/history`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BybitOrderStatusSnapshot {
    pub order_id: String,
    pub order_link_id: Option<String>,
    pub symbol: String,
    pub native_symbol: String,
    pub side: OrderSide,
    pub order_type: OrderType,
    pub market_unit: Option<BybitMarketUnit>,
    pub state: BybitExchangeOrderState,
    pub qty: Qty,
    pub cum_exec_qty: Qty,
    pub cum_exec_value: Option<Money>,
    pub price: Option<Price>,
    pub avg_price: Option<Price>,
    pub reduce_only: bool,
    pub created_at_ms: i64,
    pub observed_at: UtcInstant,
}

/// Target order reconciled across Bybit order status + `/v5/execution/list` into `OrderLedgerPort`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BybitReconcileTarget {
    pub intent_key: IntentKey,
    pub symbol: String,
    pub order_id: Option<String>,
}

impl BybitReconcileTarget {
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
