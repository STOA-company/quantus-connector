use crate::order_schemas::NhUsOrderRow;
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use qb_types::{
    time::{Clock, Deadline, FixedClock, UtcInstant},
    Currency, Money, Price, Qty, Secret,
};
use quantus_connector::{
    nh_cancel_fingerprint, nh_order_fingerprint, ApprovalRecord, IntentKey, Market, Mode,
    NhCancelOrderRequest, NhConfig, NhCredentials, NhKrVenue, NhNewOrderRequest, NhWriteGuard,
    OrderSide, OrderType, PolicySnapshot, Product, Scope, Venue,
};
use time::OffsetDateTime;

use crate::pg_faithful_ledger::PgFaithfulTestLedger;

/// `2026-11-27T00:00:00Z` (`2026-11-27 09:00:00 KST`).
pub const FIXED_UNIX_SECS: i64 = 1_795_737_600;
pub const TEST_APP_KEY: &str = "synth-nh-ord-app-key";
pub const TEST_TOKEN: &str = "synth-nh-ord-token";
pub const TEST_ACCOUNT_NO: &str = "12345678901";
pub const TEST_ACCOUNT_REF: &str = "acct-nh-ord-01";

pub struct CountingFailAfterClock {
    instant: UtcInstant,
    succeed_calls: usize,
    calls: AtomicUsize,
}

impl CountingFailAfterClock {
    pub fn new(instant: UtcInstant, succeed_calls: usize) -> Self {
        Self {
            instant,
            succeed_calls,
            calls: AtomicUsize::new(0),
        }
    }

    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::Acquire)
    }
}

impl Clock for CountingFailAfterClock {
    fn now(&self) -> Result<UtcInstant, time::error::ComponentRange> {
        let count = self.calls.fetch_add(1, Ordering::AcqRel);
        if count < self.succeed_calls {
            Ok(self.instant)
        } else {
            OffsetDateTime::from_unix_timestamp(i64::MAX).and_then(UtcInstant::from_offset)
        }
    }
}

pub fn instant_at(unix_secs: i64) -> Result<UtcInstant, Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(unix_secs)?;
    Ok(UtcInstant::from_offset(dt)?)
}

pub fn fixed_clock() -> Result<(FixedClock, UtcInstant), Box<dyn std::error::Error>> {
    let instant = instant_at(FIXED_UNIX_SECS)?;
    Ok((FixedClock(instant), instant))
}

pub fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub fn unlocked_nh_config(
    origin: &str,
    allow_overseas: bool,
) -> Result<NhConfig, Box<dyn std::error::Error>> {
    let exp = instant_at(FIXED_UNIX_SECS + 3_600)?;
    let creds = NhCredentials::new(
        Secret::new(TEST_APP_KEY.to_owned()),
        Secret::new(TEST_TOKEN.to_owned()),
    )
    .with_expires_at(exp);
    Ok(
        NhConfig::new(origin, Secret::new(TEST_ACCOUNT_NO.to_owned()), creds)
            .with_bound_account_ref(TEST_ACCOUNT_REF)
            .with_dry_run(false)
            .with_allow_overseas(allow_overseas),
    )
}

pub fn ledger_with_gen(
    generation: u64,
) -> Result<PgFaithfulTestLedger, Box<dyn std::error::Error>> {
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT_REF, generation)?;
    Ok(ledger)
}

pub fn nh_scope(market: Market, mode: Mode) -> Scope {
    Scope {
        venue: Venue::Nh,
        account_ref: TEST_ACCOUNT_REF.to_owned(),
        market,
        product: Product::Spot,
        mode,
        request_id: "req-nh-ord-001".to_owned(),
    }
}

pub fn intent(symbol: &str, side: OrderSide, seq: u32) -> IntentKey {
    IntentKey {
        account_id: TEST_ACCOUNT_REF.to_owned(),
        instrument_id: symbol.to_owned(),
        side,
        round_id: "20261127-r1".to_owned(),
        strategy_run_id: "strat-nh-test".to_owned(),
        leg_seq: seq,
    }
}

pub fn policy(
    market: Market,
    mode: Mode,
    generation: u64,
    max_notional: &str,
) -> Result<PolicySnapshot, Box<dyn std::error::Error>> {
    let ccy = match market {
        Market::Kr => Currency::new("KRW")?,
        Market::Us | Market::Crypto => Currency::new("USD")?,
    };
    Ok(PolicySnapshot {
        account_id: TEST_ACCOUNT_REF.to_owned(),
        venue: Venue::Nh,
        market,
        product: Product::Spot,
        mode,
        generation,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        max_notional: Money::parse(max_notional, ccy)?,
        expires_at: instant_at(FIXED_UNIX_SECS + 3_600)?,
    })
}

pub fn order_approval(
    scope: &Scope,
    key: &IntentKey,
    req: &NhNewOrderRequest,
    generation: u64,
    now: UtcInstant,
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    Ok(ApprovalRecord {
        intent_key: key.clone(),
        fingerprint: nh_order_fingerprint(scope, key, req)?,
        generation,
        approved_at: now,
        approval_ref: "apr-nh-001".to_owned(),
    })
}

pub fn cancel_approval(
    scope: &Scope,
    key: &IntentKey,
    req: &NhCancelOrderRequest,
    generation: u64,
    now: UtcInstant,
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    Ok(ApprovalRecord {
        intent_key: key.clone(),
        fingerprint: nh_cancel_fingerprint(scope, key, req)?,
        generation,
        approved_at: now,
        approval_ref: "apr-nh-cancel-001".to_owned(),
    })
}

pub fn guard<'a>(
    pol: &'a PolicySnapshot,
    app: &'a ApprovalRecord,
    key: &'a IntentKey,
    scope: &'a Scope,
) -> NhWriteGuard<'a> {
    NhWriteGuard {
        policy: pol,
        approval: app,
        intent_key: key,
        scope,
    }
}

pub fn kr_limit_req(
    side: OrderSide,
    qty: &str,
    price: &str,
    venue: Option<NhKrVenue>,
) -> Result<NhNewOrderRequest, Box<dyn std::error::Error>> {
    Ok(NhNewOrderRequest {
        symbol: "005930".to_owned(),
        side,
        order_type: OrderType::Limit,
        quantity: Qty::parse(qty)?,
        price: Some(Price::parse(price, Currency::new("KRW")?)?),
        kr_venue: venue,
    })
}

pub fn us_limit_req(
    symbol: &str,
    side: OrderSide,
    qty: &str,
    price: &str,
) -> Result<NhNewOrderRequest, Box<dyn std::error::Error>> {
    Ok(NhNewOrderRequest {
        symbol: symbol.to_owned(),
        side,
        order_type: OrderType::Limit,
        quantity: Qty::parse(qty)?,
        price: Some(Price::parse(price, Currency::new("USD")?)?),
        kr_venue: None,
    })
}

pub fn expect_known<T>(
    obs: qb_types::Observed<T>,
    label: &str,
) -> Result<T, Box<dyn std::error::Error>> {
    match obs {
        qb_types::Observed::Known(val) => Ok(val),
        qb_types::Observed::Unknown { reason } => {
            Err(format!("expected Known {label}, got Unknown({reason})").into())
        }
    }
}

pub fn us_unexec_row(
    orr_no: &'static str,
    qty: &'static str,
    filled: &'static str,
    can: &'static str,
    rem: &'static str,
) -> NhUsOrderRow {
    NhUsOrderRow::us_limit(orr_no, "AAPL", [qty, filled, can, rem], "185.50")
}
