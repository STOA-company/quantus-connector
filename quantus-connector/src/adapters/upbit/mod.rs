//! Private Upbit spot adapter (KRW-v1 REST, HS256/HS512 JWT + SHA-512 `query_hash`).
//!
//! Spot-only, no sandbox environment. Write client unconditionally requires loopback/mock hosts
//! and rejects `Mode::Live` fail-closed.
pub(crate) mod auth;
pub(crate) mod errors;
pub(crate) mod order_client;
pub(crate) mod order_list;
pub(crate) mod preview;
pub(crate) mod read;
pub(crate) mod read_helpers;
pub(crate) mod reconcile;

use rust_decimal::Decimal;

use crate::adapters::krw_common::{
    auth::{JwtAlg, KrwCredentials},
    tick::{AmountStepScope, KrwPublicRules, KrwTickLadder},
    KRW_MARKETS_TTL_SECS,
};

/// Official Upbit REST host (`https://api.upbit.com`, read-only opt-in only).
pub const UPBIT_OFFICIAL_HOST: &str = "api.upbit.com";
/// Exact REST origin for explicitly authorized read-only access.
pub const UPBIT_OFFICIAL_ORIGIN: &str = "https://api.upbit.com";

/// Documented Upbit KRW market minimum order notional (`5000` KRW).
pub const UPBIT_KRW_MIN_NOTIONAL: &str = "5000";

/// Official Upbit KRW-market price tick ladder `(min_price inclusive, tick)` matching
/// `docs.upbit.com/kr/docs/krw-market-info`, 2025-07-31 notice.
pub const UPBIT_KRW_TICK_LADDER_TIERS: &[(&str, &str)] = &[
    ("0", "0.00000001"),
    ("0.00001", "0.0000001"),
    ("0.0001", "0.000001"),
    ("0.001", "0.00001"),
    ("0.01", "0.0001"),
    ("0.1", "0.001"),
    ("1", "0.01"),
    ("10", "0.1"),
    ("100", "1"),
    ("1000", "1"),
    ("5000", "5"),
    ("10000", "10"),
    ("50000", "50"),
    ("100000", "100"),
    ("500000", "500"),
    ("1000000", "1000"),
    ("2000000", "1000"),
];

/// Builds Upbit's documented KRW price tick ladder.
pub fn upbit_krw_tick_ladder(
) -> Result<KrwTickLadder, crate::adapters::krw_common::tick::TickLadderValidationError> {
    KrwTickLadder::from_str_pairs(UPBIT_KRW_TICK_LADDER_TIERS)
}

pub(crate) fn upbit_krw_public_rules() -> Option<KrwPublicRules> {
    let ladder = upbit_krw_tick_ladder().ok()?;
    Some(KrwPublicRules {
        amount_step: Some(Decimal::new(1, 8)),
        amount_step_scope: Some(AmountStepScope::MarketBuyFill),
        amount_rounding: Some("truncate"),
        min_quantity: None,
        min_notional: Some(Decimal::new(5000, 0)),
        max_notional: None,
        price_tick_ladder: Some(ladder),
        price_tick_ladder_error: None,
        source: Some("https://docs.upbit.com/kr/docs/krw-market-info"),
        verified_on: Some("2026-09-26"),
    })
}

/// Configuration for [`read::UpbitReadClient`] and [`order_client::UpbitOrderClient`].
#[derive(Debug)]
pub struct UpbitConfig {
    pub base_url: String,
    pub credentials: KrwCredentials,
    pub jwt_alg: JwtAlg,
    pub allow_approved_external_read_hosts: bool,
    pub markets_ttl_secs: i64,
}

impl UpbitConfig {
    pub fn new(base_url: impl Into<String>, credentials: KrwCredentials) -> Self {
        Self {
            base_url: base_url.into(),
            credentials,
            jwt_alg: JwtAlg::Hs256,
            allow_approved_external_read_hosts: false,
            markets_ttl_secs: KRW_MARKETS_TTL_SECS,
        }
    }

    /// Selects HS256 (default) or HS512 JWT signing.
    pub fn with_jwt_alg(mut self, alg: JwtAlg) -> Self {
        self.jwt_alg = alg;
        self
    }

    /// Opts read-only client into pinned `https://api.upbit.com`. Ignored by [`order_client::UpbitOrderClient`].
    pub fn with_approved_external_read_hosts(mut self, allow: bool) -> Self {
        self.allow_approved_external_read_hosts = allow;
        self
    }

    pub fn with_markets_ttl_secs(mut self, ttl_secs: i64) -> Self {
        self.markets_ttl_secs = ttl_secs;
        self
    }
}
