//! Shared pure-Rust helpers for Korean KRW spot CEX adapters (Upbit, Bithumb, Korbit).
//!
//! Keeps tick ladders, `krw_coin_limit_only`, unpublished limit quantity steps,
//! idempotency validation, JWT/HMAC signing, strict duplicate-key-rejecting decimal JSON parsing,
//! error classification (including HTTP 200 envelopes and HTTP 429 body preservation),
//! double-evidence write gating, ledger dispatch, and conservation-checked reconciliation in one
//! place without touching `core::Venue`.
pub(crate) mod auth;
pub(crate) mod cancel_claim;
pub(crate) mod env;
pub(crate) mod errors;
pub(crate) mod http;
pub(crate) mod idempotency;
pub(crate) mod json;
pub(crate) mod order;
pub(crate) mod order_gate;
pub(crate) mod order_ledger;
pub(crate) mod reconcile_eval;
pub(crate) mod redact;
pub(crate) mod tick;
pub(crate) mod v1_parse;
pub(crate) mod v1_read;

use qb_types::{time::UtcInstant, Observed, Price};
use rust_decimal::Decimal;

use crate::{
    adapters::krw_common::errors::KrwWireError,
    core::{AssetBalance, AvailableBalanceSemantics, Market, Mode, Product},
};

/// Default TTL in seconds for cached venue market specifications (`fetch_markets`).
///
/// Matches `MARKETS_TTL_SECONDS = 60` (reduces Korbit 1+N `tickSizePolicy` fan-out).
pub const KRW_MARKETS_TTL_SECS: i64 = 60;

/// Korean KRW spot cryptocurrency exchanges owned by this module family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KrwVenue {
    Upbit,
    Bithumb,
    Korbit,
}

impl KrwVenue {
    /// Lowercase canonical wire name matching the reference client.
    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Upbit => "upbit",
            Self::Bithumb => "bithumb",
            Self::Korbit => "korbit",
        }
    }

    /// Official production HTTPS authority (pinned; read-only opt-in only, never used for writes).
    pub const fn official_https_authority(self) -> &'static str {
        match self {
            Self::Upbit => "api.upbit.com",
            Self::Bithumb => "api.bithumb.com",
            Self::Korbit => "api.korbit.co.kr",
        }
    }
}

/// Request scope binding a KRW venue, account reference, market, product, mode, and trace ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrwScope {
    pub venue: KrwVenue,
    pub account_ref: String,
    pub market: Market,
    pub product: Product,
    pub mode: Mode,
    pub request_id: String,
}

impl KrwScope {
    pub fn spot(
        venue: KrwVenue,
        account_ref: impl Into<String>,
        mode: Mode,
        request_id: impl Into<String>,
    ) -> Self {
        Self {
            venue,
            account_ref: account_ref.into(),
            market: Market::Crypto,
            product: Product::Spot,
            mode,
            request_id: request_id.into(),
        }
    }
}

/// Observed ticker / quote snapshot from a KRW spot venue (exact `Decimal` values, zero floats).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrwQuote {
    pub provider: KrwVenue,
    pub market: Market,
    pub product: Product,
    pub symbol: String,
    pub price: Price,
    pub bid: Option<Price>,
    pub ask: Option<Price>,
    pub high: Option<Price>,
    pub low: Option<Price>,
    pub volume: Option<Decimal>,
    pub quote_volume: Option<Decimal>,
    pub timestamp_ms: i64,
    pub observed_at: UtcInstant,
}

/// Single level in a KRW order book snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrwOrderBookEntry {
    pub price: Decimal,
    pub amount: Decimal,
}

/// Observed order book snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrwOrderBook {
    pub provider: KrwVenue,
    pub symbol: String,
    pub bids: Vec<KrwOrderBookEntry>,
    pub asks: Vec<KrwOrderBookEntry>,
    pub timestamp_ms: i64,
    pub observed_at: UtcInstant,
}

/// Observed OHLCV bar; `timestamp_ms` is always the bar-open UTC epoch millisecond.
///
/// Note daily candle boundary difference: Upbit resets at 00:00 UTC (09:00 KST),
/// while Bithumb resets at 00:00 KST (15:00 UTC the previous day).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrwCandle {
    pub timestamp_ms: i64,
    pub open: Decimal,
    pub high: Decimal,
    pub low: Decimal,
    pub close: Decimal,
    pub volume: Decimal,
}

/// Observed public market trade.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrwPublicTrade {
    pub id: String,
    pub symbol: String,
    pub side: crate::order::OrderSide,
    pub price: Decimal,
    pub amount: Decimal,
    pub timestamp_ms: i64,
}

/// Observed account balance snapshot with explicit settlement semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KrwBalanceSnapshot {
    pub provider: KrwVenue,
    pub market: Market,
    pub product: Product,
    pub entries: Vec<AssetBalance>,
    pub available_semantics: AvailableBalanceSemantics,
    pub observed_at: UtcInstant,
}

/// Observation wrapper preserving structured [`KrwWireError`] detail (e.g. `no_authorization_ip`,
/// HTTP 429 body/code/`Retry-After`) while converting cleanly into [`Observed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KrwObserved<T> {
    Known(T),
    Unknown { error: KrwWireError },
}

impl<T> KrwObserved<T> {
    pub fn into_observed(self) -> Observed<T> {
        match self {
            Self::Known(value) => Observed::Known(value),
            Self::Unknown { error } => Observed::Unknown {
                reason: error.reason,
            },
        }
    }
}
