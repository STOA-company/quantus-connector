//! Saxo OpenAPI domain types, SG/US/FX market slots, `external_reference`, and redacted config.
use std::{collections::BTreeMap, fmt};

use qb_types::Secret;
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use crate::{core::Mode, order::OrderSide};

pub const SAXO_EXTERNAL_REFERENCE_MAX: usize = 50;
pub const SAXO_HASHED_PREFIX: &str = "ck-";
pub const SAXO_DEFAULT_PAGE_SIZE: usize = 100;
pub const SAXO_DEFAULT_MAX_PAGES: usize = 50;
pub const SAXO_CLOSED_ASSET_TYPES: [&str; 3] = ["CfdOnStock", "CfdOnIndex", "ContractFutures"];

/// Deterministic `client_key` -> `ExternalReference` (`<= 50` chars).
///
/// Short keys (`<= 50` bytes) NOT starting with reserved prefix `"ck-"` pass through unchanged.
/// All other keys become `"ck-"` + first 40 lowercase hex digits of `sha256(client_key)` (43 chars).
pub fn saxo_external_reference(client_key: &str) -> String {
    if client_key.len() <= SAXO_EXTERNAL_REFERENCE_MAX
        && !client_key.starts_with(SAXO_HASHED_PREFIX)
    {
        return client_key.to_owned();
    }
    let digest = Sha256::digest(client_key.as_bytes());
    let first_20: Vec<u8> = digest.iter().take(20).copied().collect();
    format!("{SAXO_HASHED_PREFIX}{}", hex::encode(first_20))
}

/// Saxo market slots (`US`, `SG`, `FX`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SaxoMarket {
    Us,
    Sg,
    Fx,
}

impl SaxoMarket {
    pub fn as_code(self) -> &'static str {
        match self {
            Self::Us => "US",
            Self::Sg => "SG",
            Self::Fx => "FX",
        }
    }

    pub fn timezone(self) -> &'static str {
        match self {
            Self::Us => "America/New_York",
            Self::Sg => "Asia/Singapore",
            Self::Fx => "UTC",
        }
    }

    /// Default settlement currency for equity market slots (`FX` pairs quote explicitly).
    pub fn default_currency(self) -> &'static str {
        match self {
            Self::Us => "USD",
            Self::Sg => "SGD",
            Self::Fx => "USD",
        }
    }
}

/// Supported open Saxo asset types (CFDs & futures stay strictly closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SaxoAssetType {
    Stock,
    Etf,
    FxSpot,
}

impl SaxoAssetType {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Stock => "Stock",
            Self::Etf => "Etf",
            Self::FxSpot => "FxSpot",
        }
    }

    pub fn from_wire_str(raw: &str) -> Option<Self> {
        match raw {
            "Stock" => Some(Self::Stock),
            "Etf" => Some(Self::Etf),
            "FxSpot" => Some(Self::FxSpot),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaxoInstrument {
    pub uic: i64,
    pub asset_type: SaxoAssetType,
    pub market: SaxoMarket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaxoOrderType {
    Market,
    Limit,
    Stop,
    StopLimit,
}

impl SaxoOrderType {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Market => "Market",
            Self::Limit => "Limit",
            Self::Stop => "Stop",
            Self::StopLimit => "StopLimit",
        }
    }

    pub fn from_wire_str(raw: &str) -> Option<Self> {
        match raw {
            "Market" => Some(Self::Market),
            "Limit" => Some(Self::Limit),
            "Stop" => Some(Self::Stop),
            "StopLimit" => Some(Self::StopLimit),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaxoDurationType {
    Day,
    Gtc,
    Gtd,
    Ioc,
    Fok,
}

impl SaxoDurationType {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Day => "DayOrder",
            Self::Gtc => "GoodTillCancel",
            Self::Gtd => "GoodTillDate",
            Self::Ioc => "ImmediateOrCancel",
            Self::Fok => "FillOrKill",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaxoOrderStatus {
    Accepted,
    Open,
    Partial,
    Filled,
    Cancelled,
    Rejected,
    Unknown,
}

impl SaxoOrderStatus {
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Filled | Self::Cancelled | Self::Rejected)
    }
}

/// Persisted OAuth token state returned after a rotating refresh (all tokens redacted in `Debug`).
pub struct SaxoTokenState {
    pub access_token: Secret<String>,
    pub expires_at_unix_secs: Option<i64>,
    pub refresh_token: Option<Secret<String>>,
}

impl Clone for SaxoTokenState {
    fn clone(&self) -> Self {
        Self {
            access_token: Secret::new(self.access_token.expose().clone()),
            expires_at_unix_secs: self.expires_at_unix_secs,
            refresh_token: self
                .refresh_token
                .as_ref()
                .map(|r| Secret::new(r.expose().clone())),
        }
    }
}

impl fmt::Debug for SaxoTokenState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SaxoTokenState")
            .field("access_token", &"[REDACTED]")
            .field("expires_at_unix_secs", &self.expires_at_unix_secs)
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .finish()
    }
}

/// Redacted Saxo OpenAPI credentials (account holds opaque `AccountKey`, not `AccountId`).
pub struct SaxoCredentials {
    pub(crate) account_key: Secret<String>,
    pub(crate) app_key: Secret<String>,
    pub(crate) app_secret: Option<Secret<String>>,
    pub(crate) access_token: Secret<String>,
    pub(crate) refresh_token: Option<Secret<String>>,
    pub(crate) expires_at_unix_secs: Option<i64>,
    pub(crate) redirect_uri: Option<String>,
}

impl SaxoCredentials {
    pub fn new(
        account_key: Secret<String>,
        app_key: Secret<String>,
        access_token: Secret<String>,
    ) -> Self {
        Self {
            account_key,
            app_key,
            app_secret: None,
            access_token,
            refresh_token: None,
            expires_at_unix_secs: None,
            redirect_uri: None,
        }
    }

    pub fn with_oauth_refresh(
        mut self,
        app_secret: Secret<String>,
        refresh_token: Secret<String>,
        expires_at_unix_secs: Option<i64>,
    ) -> Self {
        self.app_secret = Some(app_secret);
        self.refresh_token = Some(refresh_token);
        self.expires_at_unix_secs = expires_at_unix_secs;
        self
    }

    pub fn with_redirect_uri(mut self, uri: impl Into<String>) -> Self {
        self.redirect_uri = Some(uri.into());
        self
    }
}

impl fmt::Debug for SaxoCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SaxoCredentials")
            .field("account_key", &"[REDACTED]")
            .field("app_key", &"[REDACTED]")
            .field(
                "app_secret",
                &self.app_secret.as_ref().map(|_| "[REDACTED]"),
            )
            .field("access_token", &"[REDACTED]")
            .field(
                "refresh_token",
                &self.refresh_token.as_ref().map(|_| "[REDACTED]"),
            )
            .field("expires_at_unix_secs", &self.expires_at_unix_secs)
            .finish()
    }
}

#[derive(Debug)]
pub struct SaxoConfig {
    pub mode: Mode,
    pub base_url: String,
    pub token_url: Option<String>,
    pub credentials: SaxoCredentials,
    pub markets: Vec<SaxoMarket>,
    pub asset_types: Vec<SaxoAssetType>,
    pub symbol_map: BTreeMap<String, SaxoInstrument>,
    pub page_size: usize,
    pub max_pages: usize,
    /// Opt-in flag allowing official Saxo HTTPS hosts for [`crate::SaxoReadClient`] only.
    /// Always ignored by [`crate::SaxoOrderClient`], which enforces loopback/mock origins.
    pub allow_approved_external_read_hosts: bool,
}

impl SaxoConfig {
    pub fn new(mode: Mode, base_url: impl Into<String>, credentials: SaxoCredentials) -> Self {
        Self {
            mode,
            base_url: base_url.into(),
            token_url: None,
            credentials,
            markets: vec![SaxoMarket::Us, SaxoMarket::Sg, SaxoMarket::Fx],
            asset_types: vec![
                SaxoAssetType::Stock,
                SaxoAssetType::Etf,
                SaxoAssetType::FxSpot,
            ],
            symbol_map: BTreeMap::new(),
            page_size: SAXO_DEFAULT_PAGE_SIZE,
            max_pages: SAXO_DEFAULT_MAX_PAGES,
            allow_approved_external_read_hosts: false,
        }
    }

    pub fn with_token_url(mut self, token_url: impl Into<String>) -> Self {
        self.token_url = Some(token_url.into());
        self
    }

    pub fn with_markets(mut self, markets: Vec<SaxoMarket>) -> Self {
        self.markets = markets;
        self
    }

    pub fn with_asset_types(mut self, asset_types: Vec<SaxoAssetType>) -> Self {
        self.asset_types = asset_types;
        self
    }

    pub fn with_symbol_map(mut self, symbol_map: BTreeMap<String, SaxoInstrument>) -> Self {
        self.symbol_map = symbol_map;
        self
    }

    pub fn with_max_pages(mut self, max_pages: usize) -> Self {
        self.max_pages = max_pages;
        self
    }

    pub fn with_approved_external_read_hosts(mut self, allow: bool) -> Self {
        self.allow_approved_external_read_hosts = allow;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaxoBalance {
    pub currency: String,
    pub cash_available: Decimal,
    pub position_value: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaxoPosition {
    pub symbol: String,
    pub market: Option<SaxoMarket>,
    pub quantity: Decimal,
    pub average_price: Decimal,
    pub last_price: Decimal,
    pub market_value: Decimal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaxoOrderSnapshot {
    pub order_id: String,
    pub symbol: String,
    pub market: Option<SaxoMarket>,
    pub side: Option<OrderSide>,
    pub order_type: Option<SaxoOrderType>,
    pub quantity: Decimal,
    pub price: Option<Decimal>,
    pub filled: Decimal,
    pub remaining: Decimal,
    pub fill_price: Option<Decimal>,
    pub status: SaxoOrderStatus,
    pub external_reference: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaxoRules {
    pub symbol: String,
    pub market: SaxoMarket,
    pub currency: String,
    pub timezone: String,
    /// Conservative: session unknown -> not tradable until verified calendar is attached.
    pub session_verified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaxoCapabilities {
    pub supports_amend: bool,
    pub markets: Vec<SaxoMarket>,
    pub asset_types: Vec<SaxoAssetType>,
    pub asset_types_closed: Vec<&'static str>,
}
