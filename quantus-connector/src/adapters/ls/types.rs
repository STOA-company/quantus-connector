//! LS Securities (`ls`) configuration and read/reconcile domain DTO types.
use std::fmt;

use qb_types::{time::UtcInstant, Money, Price, Qty, Secret};

use crate::{
    adapters::ls::env::{LsEnv, LsUsVenue, LS_MAX_PAGES},
    core::{Market, Quote, Venue},
    order::IntentKey,
};

/// Configuration for the LS Securities (`ls`) read-only and guarded write adapters.
///
/// Uses a persisted Bearer token ONLY (no automatic token issuer).
/// Safe-by-default locks: `env = LsEnv::Mock`, `dry_run = true`, `writes_verified = false`,
/// `allow_overseas = false`, `is_integrated = false`, `max_pages = 20`.
pub struct LsConfig {
    pub base_url: String,
    pub env: LsEnv,
    pub access_token: Secret<String>,
    pub mac_address: String,
    pub dry_run: bool,
    pub writes_verified: bool,
    pub allow_overseas: bool,
    pub is_integrated: bool,
    pub max_pages: usize,
    pub bound_account: Option<String>,
    pub read_account_ref: Option<String>,
    pub us_venue: Option<LsUsVenue>,
    pub order_date: Option<String>,
    pub verify_account_before_write: bool,
    pub allow_official_mock_read_host: bool,
}

impl LsConfig {
    /// Creates a safe-locked mock LS config targeting loopback `base_url` with a persisted token.
    pub fn new(base_url: impl Into<String>, access_token: Secret<String>) -> Self {
        Self {
            base_url: base_url.into(),
            env: LsEnv::Mock,
            access_token,
            mac_address: String::new(),
            dry_run: true,
            writes_verified: false,
            allow_overseas: false,
            is_integrated: false,
            max_pages: LS_MAX_PAGES,
            bound_account: None,
            read_account_ref: None,
            us_venue: None,
            order_date: None,
            verify_account_before_write: false,
            allow_official_mock_read_host: false,
        }
    }

    pub fn with_env(mut self, env: LsEnv) -> Self {
        self.env = env;
        self
    }

    pub fn with_mac_address(mut self, mac_address: impl Into<String>) -> Self {
        self.mac_address = mac_address.into();
        self
    }

    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    pub fn with_writes_verified(mut self, writes_verified: bool) -> Self {
        self.writes_verified = writes_verified;
        self
    }

    pub fn with_allow_overseas(mut self, allow_overseas: bool) -> Self {
        self.allow_overseas = allow_overseas;
        self
    }

    pub fn with_is_integrated(mut self, is_integrated: bool) -> Self {
        self.is_integrated = is_integrated;
        self
    }

    pub fn with_max_pages(mut self, max_pages: usize) -> Self {
        self.max_pages = max_pages;
        self
    }

    pub fn with_bound_account(mut self, account: impl Into<String>) -> Self {
        self.bound_account = Some(account.into());
        self
    }

    /// Binds an operator alias for inquiry scopes while preserving the wire account binding.
    pub fn with_read_account_ref(mut self, account_ref: impl Into<String>) -> Self {
        self.read_account_ref = Some(account_ref.into());
        self
    }

    pub fn with_us_venue(mut self, venue: LsUsVenue) -> Self {
        self.us_venue = Some(venue);
        self
    }

    pub fn with_order_date(mut self, ord_dt: impl Into<String>) -> Self {
        self.order_date = Some(ord_dt.into());
        self
    }

    pub fn with_verify_account_before_write(mut self, verify: bool) -> Self {
        self.verify_account_before_write = verify;
        self
    }

    /// Opts in to read-only access against `LS_PROD_BASE_URL` under `LsEnv::Mock` (ignored by write clients).
    pub fn with_allow_official_mock_read_host(mut self, allow: bool) -> Self {
        self.allow_official_mock_read_host = allow;
        self
    }
}

impl fmt::Debug for LsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LsConfig")
            .field("base_url", &self.base_url)
            .field("env", &self.env)
            .field("access_token", &"[REDACTED]")
            .field("mac_address_set", &!self.mac_address.is_empty())
            .field("dry_run", &self.dry_run)
            .field("writes_verified", &self.writes_verified)
            .field("allow_overseas", &self.allow_overseas)
            .field("is_integrated", &self.is_integrated)
            .field("max_pages", &self.max_pages)
            .field("bound_account_set", &self.bound_account.is_some())
            .field("us_venue", &self.us_venue)
            .field("order_date", &self.order_date)
            .field(
                "verify_account_before_write",
                &self.verify_account_before_write,
            )
            .field(
                "allow_official_mock_read_host",
                &self.allow_official_mock_read_host,
            )
            .finish()
    }
}

/// LS Securities supported order types (KR: Limit `"00"`, Market `"03"`; US: Limit `"00"` only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LsOrderType {
    Limit,
    Market,
}

impl LsOrderType {
    pub(crate) const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Limit => "LIMIT",
            Self::Market => "MARKET",
        }
    }

    pub(crate) const fn as_kr_price_code(self) -> &'static str {
        match self {
            Self::Limit => "00",
            Self::Market => "03",
        }
    }
}

/// Detailed LS KR (`t1101`) or US (`g3101` + `g3104`) quote snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LsQuoteSnapshot {
    pub quote: Quote,
    pub bid: Option<Price>,
    pub ask: Option<Price>,
    pub prev_close: Option<Price>,
    pub halted: Option<bool>,
}

/// Observed LS KR (`t1102`) or US (`g3101` + `g3104`) market rules and halt snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LsRulesSnapshot {
    pub provider: Venue,
    pub market: Market,
    pub symbol: String,
    pub last_price: Price,
    pub limit_up: Option<Price>,
    pub limit_down: Option<Price>,
    pub halted: Option<bool>,
    pub observed_at: UtcInstant,
}

/// Verified equity holding row parsed from KR `t0424` or US `COSOQ00201OutBlock4`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LsPosition {
    pub symbol: String,
    pub name: String,
    pub market: Market,
    pub quantity: Qty,
    pub sellable: Qty,
    pub average_price: Price,
    pub last_price: Price,
    pub market_value: Money,
}

/// Complete paginated LS positions snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LsPositionsSnapshot {
    pub provider: Venue,
    pub market: Market,
    pub positions: Vec<LsPosition>,
    pub pages_fetched: usize,
    pub observed_at: UtcInstant,
}

/// Normalized lifecycle status derived strictly from verified LS order quantities & cancel proofs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LsOrderLifecycleStatus {
    Open,
    Partial,
    Filled,
    Cancelled,
    Rejected,
    Unknown,
}

/// Verified order row from LS KR `t0425` or US `COSAQ00102` (average `fill_price` is always `None`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LsOrderRow {
    pub order_id: String,
    pub original_order_id: Option<String>,
    pub symbol: String,
    pub market: Market,
    pub venue_code: Option<String>,
    pub quantity: Option<Qty>,
    pub filled: Option<Qty>,
    pub confirmed_cancelled: Qty,
    pub remaining: Qty,
    pub price: Option<Price>,
    pub fill_price: Option<Price>,
    pub status: LsOrderLifecycleStatus,
}

/// Complete paginated LS orders snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LsOrdersSnapshot {
    pub provider: Venue,
    pub market: Market,
    pub orders: Vec<LsOrderRow>,
    pub pages_fetched: usize,
    pub observed_at: UtcInstant,
}

/// Query parameters for `Broker::ls_orders`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LsOrdersQuery {
    pub symbol: Option<String>,
    pub ord_dt: Option<String>,
    pub us_venue: Option<LsUsVenue>,
}

impl LsOrdersQuery {
    pub fn all() -> Self {
        Self::default()
    }

    pub fn with_symbol(mut self, symbol: impl Into<String>) -> Self {
        self.symbol = Some(symbol.into());
        self
    }

    pub fn with_ord_dt(mut self, ord_dt: impl Into<String>) -> Self {
        self.ord_dt = Some(ord_dt.into());
        self
    }

    pub fn with_us_venue(mut self, venue: LsUsVenue) -> Self {
        self.us_venue = Some(venue);
        self
    }
}

/// Verified broker account identity read from KR `CSPAQ12200` or US `COSOQ02701`.
///
/// `Debug` never prints the account number.
#[derive(Clone, PartialEq, Eq)]
pub struct LsAccountVerification {
    pub provider: Venue,
    pub market: Market,
    pub account_no: String,
    pub observed_at: UtcInstant,
}

impl fmt::Debug for LsAccountVerification {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LsAccountVerification")
            .field("provider", &self.provider)
            .field("market", &self.market)
            .field("account_no", &"[REDACTED]")
            .field("observed_at", &self.observed_at)
            .finish()
    }
}

/// Target order reconciled via paginated LS `t0425` (KR) or `COSAQ00102` (US) against the durable parent order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LsReconcileTarget {
    pub intent_key: IntentKey,
    pub order_id: String,
    pub symbol: String,
    pub ord_dt: Option<String>,
    pub us_venue: Option<LsUsVenue>,
}

impl LsReconcileTarget {
    pub fn new(
        intent_key: IntentKey,
        order_id: impl Into<String>,
        symbol: impl Into<String>,
    ) -> Self {
        Self {
            intent_key,
            order_id: order_id.into(),
            symbol: symbol.into(),
            ord_dt: None,
            us_venue: None,
        }
    }

    pub fn with_ord_dt(mut self, ord_dt: impl Into<String>) -> Self {
        self.ord_dt = Some(ord_dt.into());
        self
    }

    pub fn with_us_venue(mut self, venue: LsUsVenue) -> Self {
        self.us_venue = Some(venue);
        self
    }
}
