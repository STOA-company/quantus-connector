//! Kiwoom read-only quote, holding, open-order, and reconciliation DTO types.
use qb_types::{time::UtcInstant, Money, Price, Qty};

use crate::{
    adapters::kiwoom::env::KiwoomUsVenue,
    core::{Market, Quote, Venue},
    order::{IntentKey, OrderSide},
};

/// Fail-closed US trading status derived from `usa20100` (`trd_susp_tp == "0"`, symbol/venue match, `last > 0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KiwoomTradingStatus {
    Normal,
    SuspendedOrUnknown,
}

/// Full Kiwoom quote snapshot preserving best bid/ask (with crossed-book rejection) and US halt state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KiwoomQuoteSnapshot {
    pub quote: Quote,
    pub bid: Option<Price>,
    pub ask: Option<Price>,
    pub prev_close: Option<Price>,
    pub trading_status: KiwoomTradingStatus,
}

/// Verified equity holding row parsed from KR `kt00018` or US `ust21070`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KiwoomPosition {
    pub symbol: String,
    pub name: String,
    pub market: Market,
    pub quantity: Qty,
    pub sellable: Qty,
    pub average_price: Price,
    pub last_price: Price,
    pub market_value: Money,
}

/// Complete paginated Kiwoom positions snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KiwoomPositionsSnapshot {
    pub provider: Venue,
    pub market: Market,
    pub positions: Vec<KiwoomPosition>,
    pub pages_fetched: usize,
    pub observed_at: UtcInstant,
}

/// Kiwoom order execution type (`Limit` only is supported for writes; `Market`/`Close` rejected pre-send).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KiwoomOrderType {
    Limit,
    Market,
    Close,
}

impl KiwoomOrderType {
    pub(crate) fn as_wire_str(self) -> &'static str {
        match self {
            Self::Limit => "LIMIT",
            Self::Market => "MARKET",
            Self::Close => "CLOSE",
        }
    }
}

/// Normalized lifecycle status derived strictly from Kiwoom ledger quantity conservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KiwoomOrderLifecycleStatus {
    Open,
    Partial,
    Filled,
    Cancelled,
    Unknown,
}

/// Verified open or day-ledger order row from `ka10075` / `kt00007` / `ust21050` / `ust21150`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KiwoomOrderRow {
    pub order_id: String,
    pub symbol: String,
    pub market: Market,
    pub side: Option<OrderSide>,
    pub order_type: Option<KiwoomOrderType>,
    pub price: Option<Price>,
    pub quantity: Qty,
    pub filled: Qty,
    pub cancelled: Qty,
    pub remaining: Qty,
    pub fill_price: Option<Price>,
    pub status: KiwoomOrderLifecycleStatus,
}

/// Complete paginated open orders snapshot (`ka10075` / `ust21050`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KiwoomOpenOrdersSnapshot {
    pub provider: Venue,
    pub market: Market,
    pub orders: Vec<KiwoomOrderRow>,
    pub pages_fetched: usize,
    pub observed_at: UtcInstant,
}

/// Lookup target for `Broker::kiwoom_order_status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KiwoomOrderLookup {
    pub order_id: String,
    pub symbol: String,
    pub us_venue: Option<KiwoomUsVenue>,
}

impl KiwoomOrderLookup {
    pub fn new(order_id: impl Into<String>, symbol: impl Into<String>) -> Self {
        Self {
            order_id: order_id.into(),
            symbol: symbol.into(),
            us_venue: None,
        }
    }

    pub fn with_us_venue(mut self, venue: KiwoomUsVenue) -> Self {
        self.us_venue = Some(venue);
        self
    }
}

/// Target order reconciled via `kt00007` (KR) or `ust21150` (US) into `OrderLedgerPort`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KiwoomReconcileTarget {
    pub intent_key: IntentKey,
    pub order_id: String,
    pub symbol: String,
    pub us_venue: Option<KiwoomUsVenue>,
}

impl KiwoomReconcileTarget {
    pub fn new(
        intent_key: IntentKey,
        order_id: impl Into<String>,
        symbol: impl Into<String>,
    ) -> Self {
        Self {
            intent_key,
            order_id: order_id.into(),
            symbol: symbol.into(),
            us_venue: None,
        }
    }

    pub fn with_us_venue(mut self, venue: KiwoomUsVenue) -> Self {
        self.us_venue = Some(venue);
        self
    }
}
