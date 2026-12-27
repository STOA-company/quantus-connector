//! Kiwoom TR-conflict profile separation and configuration/credential types.
use std::fmt;

use qb_types::Secret;

use crate::{
    adapters::kiwoom::{
        env::{KiwoomEnv, KiwoomUsVenue, KIWOOM_MAX_PAGES},
        errors::KiwoomOrderError,
    },
    order::OrderSide,
};

pub use crate::adapters::kiwoom::read_types::{
    KiwoomOpenOrdersSnapshot, KiwoomOrderLifecycleStatus, KiwoomOrderLookup, KiwoomOrderRow,
    KiwoomOrderType, KiwoomPosition, KiwoomPositionsSnapshot, KiwoomQuoteSnapshot,
    KiwoomReconcileTarget, KiwoomTradingStatus,
};

/// Strict type-level separation between the canonical operational write path and the
/// legacy standalone SDK reference path. Fallback between URLs/TRs is
/// structurally impossible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KiwoomWriteProfile {
    /// Canonical operational write path (`POST /api/dostk/ordr` with `kt10000`/`kt10001`/`kt10003`,
    /// `POST /api/us/ordr` with `ust20000`/`ust20001`/`ust20003`).
    CanonicalRest,
    /// Offline diff/reference metadata for the legacy standalone SDK (`POST /api/dostk/order` + `kt00001`).
    /// Structurally forbidden on every write/execution path (`kiwoom_legacy_profile_write_forbidden`).
    LegacyStandaloneReference,
}

impl KiwoomWriteProfile {
    pub fn kr_order_path(self) -> &'static str {
        match self {
            Self::CanonicalRest => "/api/dostk/ordr",
            Self::LegacyStandaloneReference => "/api/dostk/order",
        }
    }

    pub fn kr_buy_tr_id(self) -> &'static str {
        match self {
            Self::CanonicalRest => "kt10000",
            Self::LegacyStandaloneReference => "kt00001",
        }
    }

    pub fn kr_sell_tr_id(self) -> Option<&'static str> {
        match self {
            Self::CanonicalRest => Some("kt10001"),
            Self::LegacyStandaloneReference => None,
        }
    }

    pub fn kr_cancel_tr_id(self) -> Option<&'static str> {
        match self {
            Self::CanonicalRest => Some("kt10003"),
            Self::LegacyStandaloneReference => None,
        }
    }

    pub fn is_write_executable(self) -> bool {
        matches!(self, Self::CanonicalRest)
    }
}

/// Sealed route token proving a write targets exclusively the canonical broker endpoints/TRs.
#[derive(Clone, Copy)]
pub(crate) struct CanonicalWriteRoute {
    _sealed: (),
}

impl CanonicalWriteRoute {
    pub(crate) fn from_profile(profile: KiwoomWriteProfile) -> Result<Self, KiwoomOrderError> {
        match profile {
            KiwoomWriteProfile::CanonicalRest => Ok(Self { _sealed: () }),
            KiwoomWriteProfile::LegacyStandaloneReference => Err(
                KiwoomOrderError::pre_send_rejected("kiwoom_legacy_profile_write_forbidden"),
            ),
        }
    }

    pub(crate) fn kr_order_path(self) -> &'static str {
        "/api/dostk/ordr"
    }

    pub(crate) fn kr_order_tr(self, side: OrderSide) -> &'static str {
        match side {
            OrderSide::Buy => "kt10000",
            OrderSide::Sell => "kt10001",
        }
    }

    pub(crate) fn kr_cancel_tr(self) -> &'static str {
        "kt10003"
    }

    pub(crate) fn us_order_path(self) -> &'static str {
        "/api/us/ordr"
    }

    pub(crate) fn us_order_tr(self, side: OrderSide) -> &'static str {
        match side {
            OrderSide::Buy => "ust20000",
            OrderSide::Sell => "ust20001",
        }
    }

    pub(crate) fn us_cancel_tr(self) -> &'static str {
        "ust20003"
    }
}

/// Stored Kiwoom Bearer credentials (`secret_key` is never stored; zero auto-reissue).
pub struct KiwoomCredentials {
    pub token: Secret<String>,
    pub token_type: String,
    pub app_key: Secret<String>,
    pub expires_dt: Option<String>,
}

impl KiwoomCredentials {
    pub fn new(token: Secret<String>, app_key: Secret<String>) -> Self {
        Self {
            token,
            token_type: "Bearer".to_owned(),
            app_key,
            expires_dt: None,
        }
    }

    pub fn with_token_type(mut self, token_type: impl Into<String>) -> Self {
        self.token_type = token_type.into();
        self
    }

    pub fn with_expires_dt(mut self, expires_dt: impl Into<String>) -> Self {
        self.expires_dt = Some(expires_dt.into());
        self
    }
}

impl fmt::Debug for KiwoomCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KiwoomCredentials")
            .field("token", &"[REDACTED]")
            .field("token_type", &self.token_type)
            .field("app_key", &"[REDACTED]")
            .field("has_expires_dt", &self.expires_dt.is_some())
            .finish()
    }
}

/// Supported `kt00018` `qry_tp` query modes (`"1"` aggregated or `"2"` individual).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KiwoomPositionQueryType {
    Aggregated,
    Individual,
}

impl KiwoomPositionQueryType {
    pub fn as_wire_str(self) -> &'static str {
        match self {
            Self::Aggregated => "1",
            Self::Individual => "2",
        }
    }
}

/// Configuration for Kiwoom read-only (`Broker<ReadOnly>`) and guarded write (`KiwoomOrderClient`).
pub struct KiwoomConfig {
    pub env: KiwoomEnv,
    pub base_url: Option<String>,
    pub credentials: KiwoomCredentials,
    pub us_venue: Option<KiwoomUsVenue>,
    pub position_query_type: Option<KiwoomPositionQueryType>,
    pub max_pages: usize,
    pub write_profile: KiwoomWriteProfile,
    pub allow_approved_external_read_hosts: bool,
}

impl KiwoomConfig {
    pub fn mock(credentials: KiwoomCredentials) -> Self {
        Self {
            env: KiwoomEnv::Mock,
            base_url: None,
            credentials,
            us_venue: None,
            position_query_type: None,
            max_pages: KIWOOM_MAX_PAGES,
            write_profile: KiwoomWriteProfile::CanonicalRest,
            allow_approved_external_read_hosts: false,
        }
    }

    pub fn new(
        env: KiwoomEnv,
        base_url: impl Into<String>,
        credentials: KiwoomCredentials,
    ) -> Self {
        Self {
            env,
            base_url: Some(base_url.into()),
            credentials,
            us_venue: None,
            position_query_type: None,
            max_pages: KIWOOM_MAX_PAGES,
            write_profile: KiwoomWriteProfile::CanonicalRest,
            allow_approved_external_read_hosts: false,
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    pub fn with_us_venue(mut self, venue: KiwoomUsVenue) -> Self {
        self.us_venue = Some(venue);
        self
    }

    pub fn with_position_query_type(mut self, query_type: KiwoomPositionQueryType) -> Self {
        self.position_query_type = Some(query_type);
        self
    }

    pub fn with_max_pages(mut self, max_pages: usize) -> Self {
        self.max_pages = max_pages;
        self
    }

    pub fn with_write_profile(mut self, profile: KiwoomWriteProfile) -> Self {
        self.write_profile = profile;
        self
    }

    /// Opts a read-only (`Broker<ReadOnly>`) adapter into the pinned official Kiwoom mock HTTPS host.
    ///
    /// Ignored by [`crate::KiwoomOrderClient`], which unconditionally enforces loopback/mock hosts.
    pub fn with_approved_external_read_hosts(mut self, allow: bool) -> Self {
        self.allow_approved_external_read_hosts = allow;
        self
    }
}

impl fmt::Debug for KiwoomConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KiwoomConfig")
            .field("env", &self.env)
            .field("base_url", &self.base_url)
            .field("credentials", &self.credentials)
            .field("us_venue", &self.us_venue)
            .field("position_query_type", &self.position_query_type)
            .field("max_pages", &self.max_pages)
            .field("write_profile", &self.write_profile)
            .field(
                "allow_approved_external_read_hosts",
                &self.allow_approved_external_read_hosts,
            )
            .finish()
    }
}
