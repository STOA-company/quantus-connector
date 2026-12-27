//! DB Securities (`dbfi`) configuration and read/reconcile domain DTO types.
use std::fmt;

use qb_types::{time::UtcInstant, Money, Price, Qty, Secret};

use crate::{
    adapters::dbfi::env::{DbfiEnv, DbfiUsVenue, DEFAULT_DBFI_MAX_PAGES},
    core::{Market, Venue},
    order::{IntentKey, OrderSide},
};

/// Configuration for the DB Securities (`dbfi`) read-only and guarded write adapters.
///
/// Safe-by-default locks: `env = DbfiEnv::Mock`, `demo_verified = false`, `dry_run = true`,
/// `allow_overseas = false`, `allow_close_orders = false`, `max_pages = 20`.
pub struct DbfiConfig {
    pub base_url: String,
    pub env: DbfiEnv,
    pub demo_verified: bool,
    pub dry_run: bool,
    pub allow_overseas: bool,
    pub allow_close_orders: bool,
    pub max_pages: usize,
    pub access_token: Option<Secret<String>>,
    pub us_venue: Option<DbfiUsVenue>,
    pub is_integrated: bool,
    pub allow_approved_external_read_hosts: bool,
}

impl DbfiConfig {
    /// Creates a safe-locked mock DBFI config targeting `base_url`.
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            env: DbfiEnv::Mock,
            demo_verified: false,
            dry_run: true,
            allow_overseas: false,
            allow_close_orders: false,
            max_pages: DEFAULT_DBFI_MAX_PAGES,
            access_token: None,
            us_venue: None,
            is_integrated: false,
            allow_approved_external_read_hosts: false,
        }
    }

    pub fn with_env(mut self, env: DbfiEnv) -> Self {
        self.env = env;
        self
    }

    pub fn with_demo_verified(mut self, demo_verified: bool) -> Self {
        self.demo_verified = demo_verified;
        self
    }

    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    pub fn with_allow_overseas(mut self, allow_overseas: bool) -> Self {
        self.allow_overseas = allow_overseas;
        self
    }

    pub fn with_allow_close_orders(mut self, allow_close_orders: bool) -> Self {
        self.allow_close_orders = allow_close_orders;
        self
    }

    pub fn with_max_pages(mut self, max_pages: usize) -> Self {
        self.max_pages = max_pages;
        self
    }

    pub fn with_access_token(mut self, token: Secret<String>) -> Self {
        self.access_token = Some(token);
        self
    }

    pub fn with_us_venue(mut self, venue: DbfiUsVenue) -> Self {
        self.us_venue = Some(venue);
        self
    }

    pub fn with_is_integrated(mut self, is_integrated: bool) -> Self {
        self.is_integrated = is_integrated;
        self
    }

    /// Opts a read-only (`Broker<ReadOnly>`) adapter into the pinned official DBFI HTTPS host.
    ///
    /// Ignored by [`crate::DbfiOrderClient`], which unconditionally enforces loopback/mock hosts.
    pub fn with_approved_external_read_hosts(mut self, allow: bool) -> Self {
        self.allow_approved_external_read_hosts = allow;
        self
    }
}

impl fmt::Debug for DbfiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbfiConfig")
            .field("base_url", &self.base_url)
            .field("env", &self.env)
            .field("demo_verified", &self.demo_verified)
            .field("dry_run", &self.dry_run)
            .field("allow_overseas", &self.allow_overseas)
            .field("allow_close_orders", &self.allow_close_orders)
            .field("max_pages", &self.max_pages)
            .field(
                "access_token",
                &self.access_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("us_venue", &self.us_venue)
            .field("is_integrated", &self.is_integrated)
            .field(
                "allow_approved_external_read_hosts",
                &self.allow_approved_external_read_hosts,
            )
            .finish()
    }
}

/// DBFI order execution type (KR supports `"00"`/`"03"`/`"81"`; US supports `Limit` `"1"` only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DbfiOrderType {
    Limit,
    Market,
    Close,
}

impl DbfiOrderType {
    pub(crate) fn as_wire_str(self) -> &'static str {
        match self {
            Self::Limit => "LIMIT",
            Self::Market => "MARKET",
            Self::Close => "CLOSE",
        }
    }

    pub(crate) fn as_kr_price_code(self) -> &'static str {
        match self {
            Self::Limit => "00",
            Self::Market => "03",
            Self::Close => "81",
        }
    }
}

/// Single order-book price level with exact decimal price and whole-share quantity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbfiOrderBookLevel {
    pub price: Price,
    pub quantity: Qty,
}

/// Observed KR or US order-book snapshot from DBFI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbfiOrderBookSnapshot {
    pub provider: Venue,
    pub market: Market,
    pub symbol: String,
    pub asks: Vec<DbfiOrderBookLevel>,
    pub bids: Vec<DbfiOrderBookLevel>,
    pub total_ask_qty: Option<Qty>,
    pub total_bid_qty: Option<Qty>,
    pub observed_at: UtcInstant,
}

/// Query parameters for `Broker::dbfi_orderable_quantity`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbfiOrderableQuery {
    pub symbol: String,
    pub side: OrderSide,
    pub price: Price,
    pub us_venue: Option<DbfiUsVenue>,
    pub is_integrated: Option<bool>,
}

/// Observed buying power / orderable quantity snapshot from DBFI `/able-orderqty`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbfiOrderableSnapshot {
    pub provider: Venue,
    pub market: Market,
    pub symbol: String,
    pub side: OrderSide,
    pub orderable_cash: Money,
    pub orderable_qty: Option<Qty>,
    pub is_integrated_margin: bool,
    pub observed_at: UtcInstant,
}

/// Verified equity holding row parsed from KR `balance` (`Out1`) or US `balance-margin` (`Out2`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbfiPosition {
    pub symbol: String,
    pub name: String,
    pub market: Market,
    pub quantity: Qty,
    pub sellable: Option<Qty>,
    pub average_price: Price,
    pub last_price: Price,
    pub market_value: Money,
}

/// Complete paginated DBFI positions snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbfiPositionsSnapshot {
    pub provider: Venue,
    pub market: Market,
    pub positions: Vec<DbfiPosition>,
    pub pages_fetched: usize,
    pub observed_at: UtcInstant,
}

/// Filter for DBFI transaction-history execution status (`ExecYn` / `OrdxctTpCode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DbfiExecutionFilter {
    All,
    Filled,
    Unfilled,
}

impl DbfiExecutionFilter {
    pub(crate) fn as_wire_code(self) -> &'static str {
        match self {
            Self::All => "0",
            Self::Filled => "1",
            Self::Unfilled => "2",
        }
    }
}

/// Query parameters for `Broker::dbfi_transaction_history`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbfiHistoryQuery {
    pub start_date: Option<String>,
    pub end_date: Option<String>,
    pub symbol: Option<String>,
    pub side: Option<OrderSide>,
    pub execution_status: DbfiExecutionFilter,
}

impl DbfiHistoryQuery {
    pub fn all() -> Self {
        Self {
            start_date: None,
            end_date: None,
            symbol: None,
            side: None,
            execution_status: DbfiExecutionFilter::All,
        }
    }
}

/// Normalized lifecycle status derived strictly from DBFI quantity & cancel conservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DbfiOrderLifecycleStatus {
    Open,
    Partial,
    Filled,
    Cancelled,
    Unknown,
}

/// Verified order row from DBFI KR `CSPAQ04800` or US `CAZCQ00100` transaction history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbfiOrderRow {
    pub order_id: String,
    pub original_order_id: Option<String>,
    pub symbol: String,
    pub market: Market,
    pub side: Option<OrderSide>,
    pub quantity: Option<Qty>,
    pub filled: Qty,
    pub cancelled: Qty,
    pub remaining: Qty,
    pub fill_price: Option<Price>,
    pub status: DbfiOrderLifecycleStatus,
}

/// Complete paginated open-orders or transaction-history snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbfiOrdersSnapshot {
    pub provider: Venue,
    pub market: Market,
    pub orders: Vec<DbfiOrderRow>,
    pub pages_fetched: usize,
    pub observed_at: UtcInstant,
}

/// Target order reconciled via paginated DBFI transaction history into `OrderLedgerPort`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbfiReconcileTarget {
    pub intent_key: IntentKey,
    pub order_id: String,
    pub symbol: String,
    pub start_date: Option<String>,
    pub end_date: Option<String>,
}

impl DbfiReconcileTarget {
    pub fn new(
        intent_key: IntentKey,
        order_id: impl Into<String>,
        symbol: impl Into<String>,
    ) -> Self {
        Self {
            intent_key,
            order_id: order_id.into(),
            symbol: symbol.into(),
            start_date: None,
            end_date: None,
        }
    }

    pub fn with_date_range(
        mut self,
        start_date: impl Into<String>,
        end_date: impl Into<String>,
    ) -> Self {
        self.start_date = Some(start_date.into());
        self.end_date = Some(end_date.into());
        self
    }
}
