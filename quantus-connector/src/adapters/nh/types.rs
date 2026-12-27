//! NH Securities (`NH PLUG` / `N2 PLUG`) configuration and domain DTO types.
use std::fmt;

use qb_types::{time::UtcInstant, Money, Price, Qty, Secret};

use crate::{
    adapters::nh::{
        auth::NhCredentials,
        env::{NhBrand, NhEnv, NhKrVenue, NH_MAX_BALANCE_PAGES, NH_MOCK_ACCT_TYPE},
    },
    core::{Market, Quote, Venue},
    order::{IntentKey, OrderSide, OrderType},
};

/// Configuration for NH Securities (`NH PLUG` / `N2 PLUG`) KR/US clients.
///
/// Safe-by-default locks: `env = NhEnv::Mock`, `brand = NhBrand::NhPlug`, `acct_type = "03"`,
/// `kr_venue = NhKrVenue::Krx`, `dry_run = true`, `allow_overseas = false`, `max_pages = 100`.
pub struct NhConfig {
    pub base_url: String,
    pub auth_base_url: Option<String>,
    pub env: NhEnv,
    pub brand: NhBrand,
    pub account_no: Secret<String>,
    pub bound_account_ref: Option<String>,
    pub acct_type: String,
    pub kr_venue: NhKrVenue,
    pub dry_run: bool,
    pub allow_overseas: bool,
    pub max_pages: usize,
    pub credentials: NhCredentials,
    /// Explicit opt-in for the official NH mock server (`moapi`); `Prod` and live stay blocked.
    pub allow_official_mock_server: bool,
}

impl NhConfig {
    /// Creates a mock NH config with writes locked and a loopback `base_url`.
    pub fn new(
        base_url: impl Into<String>,
        account_no: Secret<String>,
        credentials: NhCredentials,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            auth_base_url: None,
            env: NhEnv::Mock,
            brand: NhBrand::NhPlug,
            account_no,
            bound_account_ref: None,
            acct_type: NH_MOCK_ACCT_TYPE.to_owned(),
            kr_venue: NhKrVenue::Krx,
            dry_run: true,
            allow_overseas: false,
            max_pages: NH_MAX_BALANCE_PAGES,
            credentials,
            allow_official_mock_server: false,
        }
    }

    pub fn with_auth_base_url(mut self, auth_base_url: impl Into<String>) -> Self {
        self.auth_base_url = Some(auth_base_url.into());
        self
    }

    pub fn with_env(mut self, env: NhEnv) -> Self {
        self.env = env;
        self
    }

    pub fn with_brand(mut self, brand: NhBrand) -> Self {
        self.brand = brand;
        self
    }

    pub fn with_acct_type(mut self, acct_type: impl Into<String>) -> Self {
        self.acct_type = acct_type.into();
        self
    }

    pub fn with_bound_account_ref(mut self, account_ref: impl Into<String>) -> Self {
        self.bound_account_ref = Some(account_ref.into());
        self
    }

    pub fn with_kr_venue(mut self, kr_venue: NhKrVenue) -> Self {
        self.kr_venue = kr_venue;
        self
    }

    /// Unlocks loopback writes when set to false.
    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    pub fn with_allow_overseas(mut self, allow_overseas: bool) -> Self {
        self.allow_overseas = allow_overseas;
        self
    }

    pub fn with_max_pages(mut self, max_pages: usize) -> Self {
        self.max_pages = max_pages;
        self
    }

    /// Opts in to the official NH mock server (`moapi`) for `NhEnv::Mock`; default `false`.
    pub fn with_allow_official_mock_server(mut self, allow: bool) -> Self {
        self.allow_official_mock_server = allow;
        self
    }
}

impl fmt::Debug for NhConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NhConfig")
            .field("base_url", &self.base_url)
            .field("auth_base_url", &self.auth_base_url)
            .field("env", &self.env)
            .field("brand", &self.brand)
            .field("account_no", &"[REDACTED]")
            .field(
                "bound_account_ref",
                &self.bound_account_ref.as_ref().map(|_| "[REDACTED]"),
            )
            .field("acct_type", &self.acct_type)
            .field("kr_venue", &self.kr_venue)
            .field("dry_run", &self.dry_run)
            .field("allow_overseas", &self.allow_overseas)
            .field("max_pages", &self.max_pages)
            .field("credentials", &self.credentials)
            .field(
                "allow_official_mock_server",
                &self.allow_official_mock_server,
            )
            .finish()
    }
}

/// Verified NH KR or US quote snapshot with crossed bid/ask cleared to `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NhQuoteSnapshot {
    pub quote: Quote,
    pub bid: Option<Price>,
    pub ask: Option<Price>,
    pub prev_close: Option<Price>,
    pub limit_up: Option<Price>,
    pub limit_down: Option<Price>,
    pub kr_venue: Option<NhKrVenue>,
}

/// Verified NH equity holding row parsed from KR `balance` (+ `sellableQuantity`) or US `balance`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NhPosition {
    pub symbol: String,
    pub name: String,
    pub market: Market,
    pub quantity: Qty,
    pub sellable: Qty,
    pub average_price: Price,
    pub last_price: Price,
    pub market_value: Money,
}

/// Complete paginated NH positions snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NhPositionsSnapshot {
    pub provider: Venue,
    pub market: Market,
    pub positions: Vec<NhPosition>,
    pub pages_fetched: usize,
    pub observed_at: UtcInstant,
}

/// Normalized order lifecycle status derived strictly from NH quantity & cancel conservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NhOrderLifecycleStatus {
    Open,
    Partial,
    Filled,
    Cancelled,
    Unknown,
}

/// Verified NH order row parsed from KR `dailyOrderExecution` (`itg:<no>`) or US `unexecuted` (`us:<no>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NhOrderRow {
    pub order_id: String,
    /// Exchange order number as `"mkt:<raw>"` (KR `mkt_orr_no`) when NH returned one.
    pub market_order_id: Option<String>,
    pub original_order_id: Option<String>,
    pub symbol: String,
    pub market: Market,
    pub side: Option<OrderSide>,
    pub order_type: Option<OrderType>,
    pub quantity: Qty,
    pub filled: Qty,
    pub cancelled: Qty,
    pub remaining: Qty,
    pub price: Price,
    pub fill_price: Option<Price>,
    pub kr_venue: Option<NhKrVenue>,
    pub status: NhOrderLifecycleStatus,
}

/// Complete paginated NH orders snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NhOrdersSnapshot {
    pub provider: Venue,
    pub market: Market,
    pub orders: Vec<NhOrderRow>,
    pub pages_fetched: usize,
    pub observed_at: UtcInstant,
}

/// Target order reconciled via paginated NH KR `dailyOrderExecution` or US `unexecuted`
/// into `OrderLedgerPort::save_reconcile`.
///
/// Preserves the exact ledger `vendor_id` (`mkt:<no>` for KR, `us:<no>` for US) without any
/// caller-supplied ambiguity bypass (`exclude_order_ids` is deliberately absent).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NhReconcileTarget {
    pub intent_key: IntentKey,
    pub order_id: String,
    pub symbol: String,
    pub side: Option<OrderSide>,
    pub quantity: Option<Qty>,
    pub price: Option<Price>,
    pub kr_venue: Option<NhKrVenue>,
    pub trade_date: Option<String>,
}

impl NhReconcileTarget {
    /// Creates a US reconcile target keyed by exact `"us:<no>"` order ID and symbol.
    pub fn us(
        intent_key: IntentKey,
        order_id: impl Into<String>,
        symbol: impl Into<String>,
    ) -> Self {
        Self {
            intent_key,
            order_id: order_id.into(),
            symbol: symbol.into(),
            side: None,
            quantity: None,
            price: None,
            kr_venue: None,
            trade_date: None,
        }
    }

    /// Creates a KR reconcile target keyed by exact `"mkt:<no>"` order ID plus required order terms.
    pub fn kr(
        intent_key: IntentKey,
        order_id: impl Into<String>,
        symbol: impl Into<String>,
        side: OrderSide,
        quantity: Qty,
        price: Price,
    ) -> Self {
        Self {
            intent_key,
            order_id: order_id.into(),
            symbol: symbol.into(),
            side: Some(side),
            quantity: Some(quantity),
            price: Some(price),
            kr_venue: None,
            trade_date: None,
        }
    }

    /// Creates a KR reconcile target for an `unknown` ledger order when no `mkt:` ID was received
    /// (accepts `None` or an optional `"itg:<digits>"` hint from `/orders`).
    pub fn kr_unknown(
        intent_key: IntentKey,
        itg_order_id: Option<String>,
        symbol: impl Into<String>,
        side: OrderSide,
        quantity: Qty,
        price: Price,
    ) -> Self {
        Self::kr(
            intent_key,
            itg_order_id.unwrap_or_default(),
            symbol,
            side,
            quantity,
            price,
        )
    }

    pub fn with_kr_venue(mut self, kr_venue: NhKrVenue) -> Self {
        self.kr_venue = Some(kr_venue);
        self
    }

    pub fn with_trade_date(mut self, trade_date: impl Into<String>) -> Self {
        self.trade_date = Some(trade_date.into());
        self
    }
}

/// Target pairing a cancel intent with its original order for cumulative attribution.
/// The original order receives the snapshot and the cancel link receives the attribution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NhCancelReconcileTarget {
    pub cancel_intent_key: IntentKey,
    pub original: NhReconcileTarget,
}

impl NhCancelReconcileTarget {
    /// Creates a cancel-recovery reconcile target bound to `cancel_intent_key` and `original`.
    pub fn new(cancel_intent_key: IntentKey, original: NhReconcileTarget) -> Self {
        Self {
            cancel_intent_key,
            original,
        }
    }
}
