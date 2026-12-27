//! Private Korbit v2 spot adapter (param-based HMAC-SHA256 hex auth, `{success, data}` envelope,
//! dynamic `GET /v2/tickSizePolicy` with 60-second TTL cache).
//!
//! Spot-only, no sandbox environment. Write client unconditionally enforces loopback/mock hosts,
//! blocks `Mode::Live`, and fails closed if a KRW market's tick ladder is missing.
pub(crate) mod auth;
pub(crate) mod cache;
pub(crate) mod errors;
pub(crate) mod order_client;
pub(crate) mod parse;
pub(crate) mod parse_private;
pub(crate) mod read;
pub(crate) mod read_private;
pub(crate) mod reconcile;

use crate::adapters::krw_common::{auth::KrwCredentials, KRW_MARKETS_TTL_SECS};

/// Official Korbit REST host (`https://api.korbit.co.kr`, read-only opt-in only).
pub const KORBIT_OFFICIAL_HOST: &str = "api.korbit.co.kr";

/// Default minimum KRW notional (`5000` KRW) when caller does not override from `minOrderValue`.
pub const KORBIT_DEFAULT_KRW_MIN_NOTIONAL: &str = "5000";

/// Configuration for [`read::KorbitReadClient`] and [`order_client::KorbitOrderClient`].
#[derive(Debug)]
pub struct KorbitConfig {
    pub base_url: String,
    pub credentials: KrwCredentials,
    pub allow_approved_external_read_hosts: bool,
    pub markets_ttl_secs: i64,
}

impl KorbitConfig {
    pub fn new(base_url: impl Into<String>, credentials: KrwCredentials) -> Self {
        Self {
            base_url: base_url.into(),
            credentials,
            allow_approved_external_read_hosts: false,
            markets_ttl_secs: KRW_MARKETS_TTL_SECS,
        }
    }

    /// Opts read-only client into pinned `https://api.korbit.co.kr`. Ignored by [`order_client::KorbitOrderClient`].
    pub fn with_approved_external_read_hosts(mut self, allow: bool) -> Self {
        self.allow_approved_external_read_hosts = allow;
        self
    }

    /// Configures the `fetch_markets` + `tickSizePolicy` TTL cache duration (default `60` seconds).
    pub fn with_markets_ttl_secs(mut self, ttl_secs: i64) -> Self {
        self.markets_ttl_secs = ttl_secs;
        self
    }
}
