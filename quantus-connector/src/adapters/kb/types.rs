//! KB Securities (`B2C REST`) configuration, credentials, row identity keys, and read snapshots.
use std::{collections::BTreeMap, fmt};

use qb_types::{time::UtcInstant, Money, Price, Qty, Secret};
use serde_json::{Map, Value};

use crate::{
    adapters::kb::env::{KbEnv, KbUsVenue, DEFAULT_KB_MAX_PAGES, KB_PROD_BASE_URL},
    core::Market,
    order::{IntentKey, OrderSide},
};

/// Official SPQM2226 Record2 US holding row identity key.
pub const KB_US_ROW_KEY: &[&str] = &["is_cd", "mkt_clsf", "crncy_clsf_nm", "ln_dt", "mtrt_dt"];

/// Official SSQM1801 Record1 KR sellable holding row identity key.
pub const KB_KR_SELLABLE_ROW_KEY: &[&str] = &["is_no"];

const DEFAULT_HEADER_IP: &str = "127.0.0.1";
const DEFAULT_HEADER_MAC: &str = "00:00:00:00:00:00";

/// Redacted KB Securities B2C REST credentials (`app_key` + stored Bearer `token`).
///
/// Never stores `app_secret` and never performs automatic token renewal.
pub struct KbCredentials {
    pub app_key: Secret<String>,
    pub token: Secret<String>,
}

impl KbCredentials {
    pub fn new(app_key: Secret<String>, token: Secret<String>) -> Self {
        Self { app_key, token }
    }
}

impl fmt::Debug for KbCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KbCredentials")
            .field("app_key", &"[REDACTED]")
            .field("token", &"[REDACTED]")
            .finish()
    }
}

/// Configuration for KB Securities (`B2C REST`) read-only and guarded write clients.
///
/// Safe defaults: `dry_run = true`, `allow_overseas = false`, `is_integrated = false`.
pub struct KbConfig {
    pub env: KbEnv,
    pub base_url: String,
    pub bound_account: String,
    pub credentials: KbCredentials,
    pub us_venue: Option<KbUsVenue>,
    pub header_ip: String,
    pub header_mac: String,
    pub order_date: Option<String>,
    pub symbol_map: BTreeMap<String, String>,
    pub is_integrated: bool,
    pub allow_overseas: bool,
    /// Accept KR holdings whose row proves its own quantity (see `parse_ssqm2952_kr_holdings`).
    /// Off by default: any nonzero KR quantity is then unknown.
    pub kr_holdings_by_identity: bool,
    pub dry_run: bool,
    pub max_pages: usize,
}

impl KbConfig {
    /// Constructs a mock-only KB config targeting an explicit loopback origin with locked defaults.
    pub fn mock(
        base_url: impl Into<String>,
        bound_account: impl Into<String>,
        credentials: KbCredentials,
    ) -> Self {
        Self {
            env: KbEnv::Mock,
            base_url: base_url.into(),
            bound_account: bound_account.into(),
            credentials,
            us_venue: None,
            header_ip: DEFAULT_HEADER_IP.to_owned(),
            header_mac: DEFAULT_HEADER_MAC.to_owned(),
            order_date: None,
            symbol_map: BTreeMap::new(),
            is_integrated: false,
            allow_overseas: false,
            kr_holdings_by_identity: false,
            dry_run: true,
            max_pages: DEFAULT_KB_MAX_PAGES,
        }
    }

    /// Constructs a KB config for the pinned origin. Reads require explicit approval. Writes are blocked.
    pub fn prod(bound_account: impl Into<String>, credentials: KbCredentials) -> Self {
        Self {
            env: KbEnv::Prod,
            base_url: KB_PROD_BASE_URL.to_owned(),
            bound_account: bound_account.into(),
            credentials,
            us_venue: None,
            header_ip: DEFAULT_HEADER_IP.to_owned(),
            header_mac: DEFAULT_HEADER_MAC.to_owned(),
            order_date: None,
            symbol_map: BTreeMap::new(),
            is_integrated: false,
            allow_overseas: false,
            kr_holdings_by_identity: false,
            dry_run: true,
            max_pages: DEFAULT_KB_MAX_PAGES,
        }
    }

    pub fn with_us_venue(mut self, venue: KbUsVenue) -> Self {
        self.us_venue = Some(venue);
        self
    }

    pub fn with_header_ip(mut self, header_ip: impl Into<String>) -> Self {
        self.header_ip = header_ip.into();
        self
    }

    pub fn with_header_mac(mut self, header_mac: impl Into<String>) -> Self {
        self.header_mac = header_mac.into();
        self
    }

    pub fn with_order_date(mut self, order_date: impl Into<String>) -> Self {
        self.order_date = Some(order_date.into());
        self
    }

    pub fn with_symbol_map(mut self, symbol_map: BTreeMap<String, String>) -> Self {
        self.symbol_map = symbol_map;
        self
    }

    pub fn with_is_integrated(mut self, is_integrated: bool) -> Self {
        self.is_integrated = is_integrated;
        self
    }

    pub fn with_allow_overseas(mut self, allow_overseas: bool) -> Self {
        self.allow_overseas = allow_overseas;
        self
    }

    pub fn with_kr_holdings_by_identity(mut self, enabled: bool) -> Self {
        self.kr_holdings_by_identity = enabled;
        self
    }

    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    pub fn with_max_pages(mut self, max_pages: usize) -> Self {
        self.max_pages = max_pages;
        self
    }
}

impl fmt::Debug for KbConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KbConfig")
            .field("env", &self.env)
            .field("base_url", &self.base_url)
            .field("bound_account", &"[REDACTED]")
            .field("credentials", &self.credentials)
            .field("us_venue", &self.us_venue)
            .field("header_ip", &self.header_ip)
            .field("header_mac", &self.header_mac)
            .field("order_date", &self.order_date)
            .field("symbol_map_len", &self.symbol_map.len())
            .field("is_integrated", &self.is_integrated)
            .field("allow_overseas", &self.allow_overseas)
            .field("dry_run", &self.dry_run)
            .field("max_pages", &self.max_pages)
            .finish()
    }
}

/// Verified KB Securities holding row (KR `SSQM2952` or US `SPQM2226`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KbPosition {
    pub symbol: String,
    pub name: String,
    pub market: Market,
    pub quantity: Qty,
    pub sellable: Qty,
    pub average_price: Price,
    pub last_price: Price,
    pub market_value: Money,
}

/// Verified KB positions snapshot with page count and observation timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KbPositionsSnapshot {
    pub market: Market,
    pub positions: Vec<KbPosition>,
    pub pages_fetched: usize,
    pub observed_at: UtcInstant,
}

/// Conservative KB order lifecycle status derived from verified quantity conservation and broker rejection markers.
///
/// Unaccounted gaps without broker-confirmed cancel rows or rejection markers stay `Unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KbOrderLifecycleStatus {
    Open,
    Partial,
    Filled,
    Cancelled,
    Rejected,
    Unknown,
}

impl KbOrderLifecycleStatus {
    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Partial => "partial",
            Self::Filled => "filled",
            Self::Cancelled => "cancelled",
            Self::Rejected => "rejected",
            Self::Unknown => "unknown",
        }
    }

    /// Returns `true` when the order is confirmed terminal (`Filled`, `Cancelled`, or `Rejected`).
    pub const fn is_terminal(self) -> bool {
        match self {
            Self::Filled | Self::Cancelled | Self::Rejected => true,
            Self::Open | Self::Partial | Self::Unknown => false,
        }
    }
}

/// Single parsed KB order row from `SSQM2341` (KR) or `SPQM2204` (US).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KbOrderRow {
    pub order_id: String,
    pub symbol: String,
    pub market: Market,
    pub side: Option<OrderSide>,
    pub quantity: Qty,
    pub filled: Qty,
    pub confirmed_cancelled: Qty,
    pub remaining: Qty,
    pub price: Option<Price>,
    pub fill_price: Option<Price>,
    pub status: KbOrderLifecycleStatus,
}

/// Complete paginated KB order list snapshot (`SSQM2341` or `SPQM2204`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KbOrdersSnapshot {
    pub market: Market,
    pub order_date: String,
    pub orders: Vec<KbOrderRow>,
    pub pages_fetched: usize,
    pub observed_at: UtcInstant,
}

/// Target descriptor for read-only KB reconciliation against [`crate::OrderLedgerPort`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KbReconcileTarget {
    pub intent_key: IntentKey,
    pub order_id: String,
    pub symbol: String,
}

/// Target descriptor for KB cancellation reconciliation against [`crate::CancelLedgerPort`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KbCancelReconcileTarget {
    pub cancel_intent_key: IntentKey,
    pub original_intent_key: IntentKey,
    pub original_order_id: String,
    pub symbol: String,
}

/// Cross-page and same-page row deduplicator enforcing verbatim identity equality.
///
/// - Identical rows repeated within the same page or on a later page are skipped (never double-counted).
/// - Any same-page or cross-page row with the same identity key but different payload values fails closed.
pub(crate) struct KbPageRows<'a> {
    key_fields: &'static [&'static str],
    conflict_reason: &'static str,
    seen: BTreeMap<Vec<Option<String>>, &'a Map<String, Value>>,
}

impl<'a> KbPageRows<'a> {
    pub(crate) fn new(key_fields: &'static [&'static str], conflict_reason: &'static str) -> Self {
        Self {
            key_fields,
            conflict_reason,
            seen: BTreeMap::new(),
        }
    }

    pub(crate) fn add_page(
        &mut self,
        page: &'a [Map<String, Value>],
    ) -> Result<Vec<&'a Map<String, Value>>, String> {
        let mut fresh = Vec::new();
        let mut current: BTreeMap<Vec<Option<String>>, &'a Map<String, Value>> = BTreeMap::new();
        for row in page {
            let identity: Vec<Option<String>> = self
                .key_fields
                .iter()
                .map(|field| row.get(*field).map(row_key_component))
                .collect();
            if let Some(&prev_row) = self.seen.get(&identity).or_else(|| current.get(&identity)) {
                if prev_row == row {
                    continue;
                }
                return Err(self.conflict_reason.to_owned());
            }
            current.insert(identity, row);
            fresh.push(row);
        }
        self.seen.extend(current);
        Ok(fresh)
    }
}

fn row_key_component(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other @ (Value::Null
        | Value::Bool(_)
        | Value::Number(_)
        | Value::Array(_)
        | Value::Object(_)) => other.to_string(),
    }
}
