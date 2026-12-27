//! Shared order fixtures; the clock is fixed so equal orders produce equal signed bytes.
use std::{future::Future, time::Duration};

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Money, Secret,
};
use quantus_connector::{
    ApprovalRecord, IntentKey, Market, Mode, OrderSide, PayloadFingerprint, PolicySnapshot,
    Product, Scope, Venue,
};
use time::OffsetDateTime;

pub type TestError = Box<dyn std::error::Error>;
pub type TestResult = Result<(), TestError>;

const FIXED_UNIX_SECS: i64 = 1_763_769_600;

/// Policy, approval, intent and scope for one BTC/USDT buy order.
pub struct Order {
    pub scope: Scope,
    pub key: IntentKey,
    pub policy: PolicySnapshot,
    pub clock: FixedClock,
}

impl Order {
    pub fn new(venue: Venue, product: Product, mode: Mode) -> Result<Self, TestError> {
        let symbol = symbol(product);
        let scope = Scope {
            venue,
            account_ref: "acct-1".to_owned(),
            market: Market::Crypto,
            product,
            mode,
            request_id: "req-1".to_owned(),
        };
        let key = IntentKey {
            round_id: "round-1".to_owned(),
            account_id: scope.account_ref.clone(),
            strategy_run_id: "run-1".to_owned(),
            instrument_id: symbol.to_owned(),
            side: OrderSide::Buy,
            leg_seq: 1,
        };
        let policy = PolicySnapshot {
            account_id: scope.account_ref.clone(),
            venue,
            market: scope.market,
            product,
            mode,
            allow_orders: true,
            dry_run: false,
            revoked: false,
            generation: 1,
            max_notional: Money::parse("1000", Currency::new("USDT")?)?,
            expires_at: instant(FIXED_UNIX_SECS + 600)?,
        };
        Ok(Self {
            scope,
            key,
            policy,
            clock: FixedClock(instant(FIXED_UNIX_SECS)?),
        })
    }

    pub fn approval(&self, fingerprint: PayloadFingerprint) -> Result<ApprovalRecord, TestError> {
        Ok(ApprovalRecord {
            intent_key: self.key.clone(),
            fingerprint,
            generation: 1,
            approval_ref: "approval-1".to_owned(),
            approved_at: instant(FIXED_UNIX_SECS)?,
        })
    }
}

pub fn symbol(product: Product) -> &'static str {
    match product {
        Product::Spot => "BTC/USDT",
        Product::Linear | Product::Future | Product::Option => "BTC/USDT:USDT",
    }
}

fn instant(unix_secs: i64) -> Result<UtcInstant, TestError> {
    Ok(UtcInstant::from_offset(
        OffsetDateTime::from_unix_timestamp(unix_secs)?,
    )?)
}

pub fn synthetic(value: &str) -> Secret<String> {
    Secret::new(value.to_owned())
}

pub fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub fn block_on<F: Future>(future: F) -> Result<F::Output, std::io::Error> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    Ok(runtime.block_on(future))
}
