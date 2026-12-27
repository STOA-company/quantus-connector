//! Meritz configuration, read-only DTOs, order history rows, and reconciliation targets.
use std::fmt;

use qb_types::{time::UtcInstant, Money, Price, Qty};

use crate::{
    adapters::meritz::{
        auth::MeritzCredentials,
        env::{MeritzEnv, MeritzUsVenue, MERITZ_MAX_PAGES},
    },
    core::{Market, Quote},
    order::{IntentKey, OrderSide},
};

/// Meritz configuration with all write & overseas locks closed by default.
pub struct MeritzConfig {
    pub env: MeritzEnv,
    pub base_url: String,
    pub credentials: MeritzCredentials,
    pub virtual_account: bool,
    pub spec_verified: bool,
    pub allow_live_orders: bool,
    pub dry_run: bool,
    pub allow_overseas: bool,
    pub us_venue: Option<MeritzUsVenue>,
    pub bound_account: Option<String>,
    pub max_pages: usize,
}

impl MeritzConfig {
    /// Creates a default locked Mock configuration:
    /// `virtual_account=false`, `spec_verified=false`, `allow_live_orders=false`,
    /// `dry_run=true`, `allow_overseas=false`.
    pub fn new(base_url: impl Into<String>, credentials: MeritzCredentials) -> Self {
        Self {
            env: MeritzEnv::Mock,
            base_url: base_url.into(),
            credentials,
            virtual_account: false,
            spec_verified: false,
            allow_live_orders: false,
            dry_run: true,
            allow_overseas: false,
            us_venue: None,
            bound_account: None,
            max_pages: MERITZ_MAX_PAGES,
        }
    }

    pub fn with_env(mut self, env: MeritzEnv) -> Self {
        self.env = env;
        self
    }

    pub fn with_virtual_account(mut self, virtual_account: bool) -> Self {
        self.virtual_account = virtual_account;
        self
    }

    pub fn with_spec_verified(mut self, spec_verified: bool) -> Self {
        self.spec_verified = spec_verified;
        self
    }

    pub fn with_allow_live_orders(mut self, allow_live_orders: bool) -> Self {
        self.allow_live_orders = allow_live_orders;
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

    pub fn with_us_venue(mut self, venue: MeritzUsVenue) -> Self {
        self.us_venue = Some(venue);
        self
    }

    pub fn with_bound_account(mut self, account: impl Into<String>) -> Self {
        self.bound_account = Some(account.into());
        self
    }

    pub fn with_max_pages(mut self, max_pages: usize) -> Self {
        self.max_pages = max_pages;
        self
    }
}

impl fmt::Debug for MeritzConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeritzConfig")
            .field("env", &self.env)
            .field("base_url", &self.base_url)
            .field("credentials", &self.credentials)
            .field("virtual_account", &self.virtual_account)
            .field("spec_verified", &self.spec_verified)
            .field("allow_live_orders", &self.allow_live_orders)
            .field("dry_run", &self.dry_run)
            .field("allow_overseas", &self.allow_overseas)
            .field("us_venue", &self.us_venue)
            .field("bound_account", &"[REDACTED]")
            .field("max_pages", &self.max_pages)
            .finish()
    }
}

/// Meritz order type (`Limit` only; `Market` is explicitly refused pre-send).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MeritzOrderType {
    Limit,
    Market,
}

impl MeritzOrderType {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Limit => "LIMIT",
            Self::Market => "MARKET",
        }
    }
}

/// Trading halt signal from Meritz KR quote (`"Y"` => `Halted`; native `"N"` never proves tradable).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MeritzTradingStatus {
    Halted,
    Unknown,
}

/// Combined Meritz KR or US quote + top-of-book snapshot (crossed bid > ask cleared to `None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeritzQuoteSnapshot {
    pub quote: Quote,
    pub bid: Option<Price>,
    pub ask: Option<Price>,
    pub prev_close: Option<Price>,
    pub limit_up: Option<Price>,
    pub limit_down: Option<Price>,
    pub trading_status: MeritzTradingStatus,
}

/// Single Meritz KR (`주식일반`) or US (`rmnd_clcd="1"`) equity holding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeritzPosition {
    pub symbol: String,
    pub name: String,
    pub market: Market,
    pub quantity: Qty,
    pub sellable: Qty,
    pub average_price: Price,
    pub last_price: Price,
    pub market_value: Money,
}

/// Complete paginated Meritz holdings snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeritzPositionsSnapshot {
    pub market: Market,
    pub positions: Vec<MeritzPosition>,
    pub pages_fetched: usize,
    pub observed_at: UtcInstant,
}

/// Normalized lifecycle status derived from Meritz order history arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MeritzOrderLifecycleStatus {
    Open,
    Partial,
    Filled,
    Cancelled,
    Rejected,
    Unknown,
}

/// Single normalized Meritz KR or US order history row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeritzOrderRow {
    pub order_id: String,
    pub symbol: String,
    pub market: Market,
    pub side: Option<OrderSide>,
    pub order_type: Option<MeritzOrderType>,
    pub quantity: Qty,
    pub filled: Qty,
    pub cancelled: Qty,
    pub remaining: Option<Qty>,
    pub price: Option<Price>,
    pub fill_price: Option<Price>,
    pub order_date: Option<String>,
    pub us_venue: Option<MeritzUsVenue>,
    pub status: MeritzOrderLifecycleStatus,
}

/// Complete paginated Meritz order history snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeritzOrdersSnapshot {
    pub market: Market,
    pub orders: Vec<MeritzOrderRow>,
    pub pages_fetched: usize,
    pub observed_at: UtcInstant,
}

/// Lookup descriptor for querying a single Meritz KR or US order status across all pages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeritzOrderLookup {
    pub order_id: String,
    pub symbol: String,
}

impl MeritzOrderLookup {
    pub fn new(order_id: impl Into<String>, symbol: impl Into<String>) -> Self {
        Self {
            order_id: order_id.into(),
            symbol: symbol.into(),
        }
    }
}

/// Target order reconciled against Meritz order history and persisted to `OrderLedgerPort`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MeritzReconcileTarget {
    pub intent_key: IntentKey,
    pub order_id: String,
    pub symbol: String,
    /// Optional expected parent key, checked against the durable cancel link.
    pub original_intent_key: Option<IntentKey>,
}

impl MeritzReconcileTarget {
    pub fn new(
        intent_key: IntentKey,
        order_id: impl Into<String>,
        symbol: impl Into<String>,
    ) -> Self {
        Self {
            intent_key,
            order_id: order_id.into(),
            symbol: symbol.into(),
            original_intent_key: None,
        }
    }

    /// Attaches the original order's ledger [`IntentKey`] to establish the prior cancel baseline
    /// when reconciling a linked cancel intent.
    pub fn with_original_intent_key(mut self, original_intent_key: IntentKey) -> Self {
        self.original_intent_key = Some(original_intent_key);
        self
    }
}
