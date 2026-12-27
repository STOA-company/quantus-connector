//! DigitalX Open API v2 domain types, config, and symbol/clientOrderId validation.
use rust_decimal::Decimal;

use crate::{
    adapters::digitalx::auth::DigitalXCredentials, core::ConnectorError, order::OrderSide,
};

/// Configuration for the DigitalX Open API v2 read and write clients.
#[derive(Debug)]
pub struct DigitalXConfig {
    pub base_url: String,
    pub credentials: DigitalXCredentials,
    /// Opt-in flag allowing official HTTPS read host for [`crate::DigitalXReadClient`] only.
    /// Always ignored by [`crate::DigitalXOrderClient`], which enforces loopback/mock origins.
    pub allow_approved_external_read_hosts: bool,
}

impl DigitalXConfig {
    pub fn new(base_url: impl Into<String>, credentials: DigitalXCredentials) -> Self {
        Self {
            base_url: base_url.into(),
            credentials,
            allow_approved_external_read_hosts: false,
        }
    }

    pub fn with_approved_external_read_hosts(mut self, allow: bool) -> Self {
        self.allow_approved_external_read_hosts = allow;
        self
    }
}

/// Converts canonical `BASE/QUOTE` (e.g. `BTC/KRW`) to DigitalX native `base_quote` (`btc_krw`).
pub fn digitalx_to_native_symbol(symbol: &str) -> Result<String, ConnectorError> {
    let Some((base, quote)) = symbol.split_once('/') else {
        return Err(ConnectorError::invalid_config("digitalx_invalid_symbol"));
    };
    if !is_asset_token(base) || !is_asset_token(quote) {
        return Err(ConnectorError::invalid_config("digitalx_invalid_symbol"));
    }
    Ok(format!(
        "{}_{}",
        base.to_ascii_lowercase(),
        quote.to_ascii_lowercase()
    ))
}

/// Converts DigitalX native `base_quote` (`btc_krw`) to canonical `BASE/QUOTE` (`BTC/KRW`).
pub fn digitalx_from_native_symbol(native: &str) -> Result<String, ConnectorError> {
    let Some((base, quote)) = native.split_once('_') else {
        return Err(ConnectorError::invalid_config("digitalx_invalid_symbol"));
    };
    if !is_asset_token(base) || !is_asset_token(quote) {
        return Err(ConnectorError::invalid_config("digitalx_invalid_symbol"));
    }
    Ok(format!(
        "{}/{}",
        base.to_ascii_uppercase(),
        quote.to_ascii_uppercase()
    ))
}

fn is_asset_token(token: &str) -> bool {
    !token.is_empty() && token.len() <= 20 && token.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Validates DigitalX `clientOrderId` pattern `[0-9a-zA-Z.:_-]{1,36}`.
pub fn digitalx_is_valid_client_order_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 36
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'_' | b'-'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigitalXOrderType {
    Limit,
    Market,
    Best,
}

impl DigitalXOrderType {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Limit => "limit",
            Self::Market => "market",
            Self::Best => "best",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigitalXTimeInForce {
    Gtc,
    Ioc,
    Fok,
    Po,
}

impl DigitalXTimeInForce {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Gtc => "gtc",
            Self::Ioc => "ioc",
            Self::Fok => "fok",
            Self::Po => "po",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigitalXStp {
    None,
    CancelTaker,
    CancelMaker,
    CancelBoth,
}

impl DigitalXStp {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::CancelTaker => "cancelTaker",
            Self::CancelMaker => "cancelMaker",
            Self::CancelBoth => "cancelBoth",
        }
    }
}

/// Confirmed quotation candle intervals (`"1","5","15","30","60","240","1D","1W"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigitalXCandleInterval {
    M1,
    M5,
    M15,
    M30,
    H1,
    H4,
    D1,
    W1,
}

impl DigitalXCandleInterval {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::M1 => "1",
            Self::M5 => "5",
            Self::M15 => "15",
            Self::M30 => "30",
            Self::H1 => "60",
            Self::H4 => "240",
            Self::D1 => "1D",
            Self::W1 => "1W",
        }
    }
}

/// Normalized DigitalX order lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DigitalXOrderStatus {
    Pending,
    Open,
    PartiallyFilled,
    Filled,
    Canceled,
    PartiallyFilledCanceled,
    Expired,
    Unknown,
}

impl DigitalXOrderStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Filled | Self::Canceled | Self::PartiallyFilledCanceled | Self::Expired
        )
    }
}

/// XOR lookup key for `GET /v2/orders`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DigitalXOrderLookup {
    OrderId(String),
    ClientOrderId(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigitalXMarketPair {
    pub symbol: String,
    pub native: String,
    pub base: String,
    pub quote: String,
    pub active: bool,
    pub min_order_value: Option<Decimal>,
    pub max_order_value: Option<Decimal>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigitalXTickTier {
    pub price_from: Decimal,
    pub price_to: Option<Decimal>,
    pub tick_size: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigitalXTicker {
    pub symbol: String,
    pub close: Decimal,
    pub best_bid: Decimal,
    pub best_ask: Decimal,
    pub high: Decimal,
    pub low: Decimal,
    pub volume: Decimal,
    pub quote_volume: Decimal,
    pub last_traded_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigitalXBookLevel {
    pub price: Decimal,
    pub qty: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigitalXOrderBook {
    pub symbol: String,
    pub bids: Vec<DigitalXBookLevel>,
    pub asks: Vec<DigitalXBookLevel>,
    pub timestamp_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigitalXPublicTrade {
    pub id: String,
    pub symbol: String,
    pub side: OrderSide,
    pub price: Decimal,
    pub qty: Decimal,
    pub timestamp_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigitalXCandle {
    pub timestamp_ms: i64,
    pub open: Decimal,
    pub high: Decimal,
    pub low: Decimal,
    pub close: Decimal,
    pub volume: Decimal,
}

/// Exact spot balance entry (`locked = tradeInUse + withdrawalInUse`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigitalXBalanceEntry {
    pub asset: String,
    pub available: Decimal,
    pub trade_in_use: Decimal,
    pub withdrawal_in_use: Decimal,
    pub locked: Decimal,
}

/// Exact DigitalX order snapshot keeping base qty separate from quote budget.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigitalXOrderSnapshot {
    pub order_id: String,
    pub client_order_id: Option<String>,
    pub symbol: String,
    pub side: Option<OrderSide>,
    pub order_type: Option<DigitalXOrderType>,
    /// `None` for quote-budget buys (`market`/`best` buy).
    pub amount_base: Option<Decimal>,
    /// `Some(amt)` for quote-budget buys (`market`/`best` buy).
    pub amount_quote: Option<Decimal>,
    /// Exchange-reported executed quote cost excluding fees (`filledAmt`).
    pub cost_quote: Option<Decimal>,
    pub price: Option<Decimal>,
    pub filled_base: Decimal,
    /// `Some(0)` when terminal, `None` for open quote-budget buys, `(qty - filled).max(0)` else.
    pub remaining_base: Option<Decimal>,
    pub status: DigitalXOrderStatus,
    pub raw_status: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DigitalXMyTrade {
    pub trade_id: String,
    pub order_id: String,
    pub symbol: String,
    pub side: Option<OrderSide>,
    pub price: Decimal,
    pub qty: Decimal,
    pub fee_qty: Decimal,
    pub fee_currency: String,
    pub traded_at_ms: i64,
}
