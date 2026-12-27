//! Private Bithumb spot adapter (Upbit-compatible v1 public + v1/v2 mixed private REST).
//!
//! Key differences from Upbit:
//! - JWT payload REQUIRES integer `timestamp` (Unix ms) even when request params are empty.
//! - Candle `to` parameter MUST be **naive KST** (`YYYY-MM-DDTHH:MM:SS`, no timezone suffix).
//! - Daily candles reset at 00:00 KST (15:00 UTC the previous day), not 00:00 UTC.
//! - Private trading endpoints mix v1 (`GET /v1/accounts`, `GET /v1/order`) and v2
//!   (`POST /v2/orders`, `DELETE /v2/order`, `GET /v2/orders/pending`, `GET /v2/orders/history`).
//! - `client_order_id` regex is `[A-Za-z0-9_-]{1,36}` (no `.` allowed!).
//! - Bithumb publishes KRW `order_quantity` step `0.00000001` directly on its policy page.
pub(crate) mod auth;
pub(crate) mod errors;
pub(crate) mod order_client;
pub(crate) mod read;
pub(crate) mod read_helpers;
pub(crate) mod reconcile;

use rust_decimal::Decimal;

use crate::adapters::krw_common::{
    auth::{JwtAlg, KrwCredentials},
    tick::{AmountStepScope, KrwPublicRules, KrwTickLadder, TickLadderValidationError},
    KRW_MARKETS_TTL_SECS,
};

/// Official Bithumb REST host (`https://api.bithumb.com`, read-only opt-in only).
pub const BITHUMB_OFFICIAL_HOST: &str = "api.bithumb.com";

/// Documented Bithumb KRW market minimum order notional (`5000` KRW).
pub const BITHUMB_KRW_MIN_NOTIONAL: &str = "5000";

/// Documented Bithumb KRW market published minimum order quantity increment (`0.00000001`).
pub const BITHUMB_KRW_AMOUNT_STEP: &str = "0.00000001";

/// Official Bithumb KRW-market price tick ladder `(min_price inclusive, tick)` matching
/// `support.bithumb.com/hc/ko/articles/51036972377241`, 2026-08-11.
pub const BITHUMB_KRW_TICK_LADDER_TIERS: &[(&str, &str)] = &[
    ("0", "0.0001"),
    ("1", "0.001"),
    ("10", "0.01"),
    ("100", "1"),
    ("1000", "1"),
    ("5000", "5"),
    ("10000", "10"),
    ("50000", "50"),
    ("100000", "100"),
    ("500000", "500"),
    ("1000000", "1000"),
];

/// Builds Bithumb's documented KRW price tick ladder.
pub fn bithumb_krw_tick_ladder() -> Result<KrwTickLadder, TickLadderValidationError> {
    KrwTickLadder::from_str_pairs(BITHUMB_KRW_TICK_LADDER_TIERS)
}

pub(crate) fn bithumb_krw_public_rules() -> Option<KrwPublicRules> {
    let ladder = bithumb_krw_tick_ladder().ok()?;
    Some(KrwPublicRules {
        amount_step: Some(Decimal::new(1, 8)),
        amount_step_scope: Some(AmountStepScope::OrderQuantity),
        amount_rounding: None,
        min_quantity: None,
        min_notional: Some(Decimal::new(5000, 0)),
        max_notional: None,
        price_tick_ladder: Some(ladder),
        price_tick_ladder_error: None,
        source: Some("https://support.bithumb.com/hc/ko/articles/51036972377241"),
        verified_on: Some("2026-09-26"),
    })
}

/// Configuration for [`read::BithumbReadClient`] and [`order_client::BithumbOrderClient`].
#[derive(Debug)]
pub struct BithumbConfig {
    pub base_url: String,
    pub credentials: KrwCredentials,
    pub jwt_alg: JwtAlg,
    pub allow_approved_external_read_hosts: bool,
    pub markets_ttl_secs: i64,
}

impl BithumbConfig {
    pub fn new(base_url: impl Into<String>, credentials: KrwCredentials) -> Self {
        Self {
            base_url: base_url.into(),
            credentials,
            jwt_alg: JwtAlg::Hs256,
            allow_approved_external_read_hosts: false,
            markets_ttl_secs: KRW_MARKETS_TTL_SECS,
        }
    }

    pub fn with_jwt_alg(mut self, alg: JwtAlg) -> Self {
        self.jwt_alg = alg;
        self
    }

    /// Opts read-only client into pinned `https://api.bithumb.com`. Ignored by [`order_client::BithumbOrderClient`].
    pub fn with_approved_external_read_hosts(mut self, allow: bool) -> Self {
        self.allow_approved_external_read_hosts = allow;
        self
    }

    pub fn with_markets_ttl_secs(mut self, ttl_secs: i64) -> Self {
        self.markets_ttl_secs = ttl_secs;
        self
    }
}
