#[path = "../common/pg_faithful_ledger.rs"]
pub mod pg_ledger;

#[path = "../common/kb_http_fixture.rs"]
pub mod http_fixture;
pub use http_fixture::*;

use std::time::Duration;

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Money, Price, Qty, Secret,
};
use quantus_connector::{
    ApprovalRecord, IntentKey, KbConfig, KbCredentials, KbUsVenue, Market, Mode, OrderSide,
    PayloadFingerprint, PolicySnapshot, Product, Scope, Venue,
};
use time::OffsetDateTime;

pub type TestResult = Result<(), Box<dyn std::error::Error>>;

pub const TEST_APP_KEY: &str = "kb-order-appkey-0001";
pub const TEST_TOKEN: &str = "kb-order-token-0001";
pub const TEST_ACCOUNT: &str = "acct-kb-order-01";
pub const FIXED_UNIX_SECS: i64 = 1_760_061_600;

pub fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub fn clock() -> Result<(FixedClock, UtcInstant), Box<dyn std::error::Error>> {
    clock_at(0)
}

pub fn clock_at(offset_secs: i64) -> Result<(FixedClock, UtcInstant), Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(FIXED_UNIX_SECS + offset_secs)?;
    let now = UtcInstant::from_offset(dt)?;
    Ok((FixedClock(now), now))
}

pub fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub fn creds() -> KbCredentials {
    KbCredentials::new(
        Secret::new(TEST_APP_KEY.to_owned()),
        Secret::new(TEST_TOKEN.to_owned()),
    )
}

pub fn kr_write_cfg(origin: &str) -> KbConfig {
    KbConfig::mock(origin, TEST_ACCOUNT, creds())
        .with_dry_run(false)
        .with_order_date("20261005")
}

pub fn us_write_cfg(origin: &str, is_integrated: bool) -> KbConfig {
    KbConfig::mock(origin, TEST_ACCOUNT, creds())
        .with_us_venue(KbUsVenue::Nasdaq)
        .with_allow_overseas(true)
        .with_is_integrated(is_integrated)
        .with_dry_run(false)
        .with_order_date("20261005")
}

pub fn scope(market: Market, mode: Mode) -> Scope {
    Scope {
        venue: Venue::Kb,
        account_ref: TEST_ACCOUNT.to_owned(),
        market,
        product: Product::Spot,
        mode,
        request_id: "req-kb-order-01".to_owned(),
    }
}

pub fn intent_key(symbol: &str, side: OrderSide, leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: "round-kb-20261005".to_owned(),
        account_id: TEST_ACCOUNT.to_owned(),
        strategy_run_id: "strat-kb-01".to_owned(),
        instrument_id: symbol.to_owned(),
        side,
        leg_seq,
    }
}

pub fn policy(
    market: Market,
    mode: Mode,
    generation: u64,
    now: UtcInstant,
) -> Result<PolicySnapshot, Box<dyn std::error::Error>> {
    let ccy = if market == Market::Kr { "KRW" } else { "USD" };
    let max = if market == Market::Kr {
        "100000000"
    } else {
        "100000"
    };
    let exp = UtcInstant::from_offset(now.utc() + Duration::from_secs(3600))?;
    Ok(PolicySnapshot {
        account_id: TEST_ACCOUNT.to_owned(),
        venue: Venue::Kb,
        market,
        product: Product::Spot,
        mode,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        generation,
        max_notional: Money::parse(max, Currency::new(ccy)?)?,
        expires_at: exp,
    })
}

pub fn approval(
    key: &IntentKey,
    fp: PayloadFingerprint,
    generation: u64,
    now: UtcInstant,
) -> ApprovalRecord {
    ApprovalRecord {
        intent_key: key.clone(),
        fingerprint: fp,
        generation,
        approval_ref: "appr-kb-001".to_owned(),
        approved_at: now,
    }
}

pub fn qty(val: &str) -> Result<Qty, Box<dyn std::error::Error>> {
    Ok(Qty::parse(val)?)
}

pub fn price(val: &str, ccy: &str) -> Result<Price, Box<dyn std::error::Error>> {
    Ok(Price::parse(val, Currency::new(ccy)?)?)
}
