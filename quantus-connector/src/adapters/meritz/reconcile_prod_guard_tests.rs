//! An operator-approved official-host handle must never reach Meritz order reconciliation I/O.
use std::time::Duration;

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Secret,
};
use time::OffsetDateTime;

use crate::{
    adapters::meritz::{
        auth::MeritzCredentials,
        env::{MeritzEnv, MERITZ_PROD_BASE_URL},
        read_origin::validate_meritz_read_origin,
        types::{MeritzConfig, MeritzReconcileTarget},
    },
    core::ReadOnly,
    test_support::InMemoryLedger,
    Broker, BrokerConfig, ConnectorError, IntentKey, Market, Mode, OrderSide, Product, Scope,
    Venue,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const ALIAS: &str = "acct-meritz-guard";

fn approved_prod_broker() -> Result<Broker<ReadOnly>, ConnectorError> {
    let credentials = MeritzCredentials::with_token(
        Secret::new("meritz-guard-app-key".to_owned()),
        Secret::new("meritz-guard-access-token".to_owned()),
        "AABBCCDDEEFF",
    );
    let config = MeritzConfig::new(MERITZ_PROD_BASE_URL, credentials)
        .with_env(MeritzEnv::Prod)
        .with_allow_overseas(true)
        .with_bound_account(ALIAS);
    Broker::read_only_with_operator_approval(
        BrokerConfig::new().with_meritz(config),
        "TEST-1",
        "true",
    )
}

fn key(symbol: &str, leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: "round-meritz-guard".to_owned(),
        account_id: ALIAS.to_owned(),
        strategy_run_id: "strat-meritz-guard".to_owned(),
        instrument_id: symbol.to_owned(),
        side: OrderSide::Buy,
        leg_seq,
    }
}

fn scope(market: Market) -> Scope {
    Scope {
        venue: Venue::Meritz,
        account_ref: ALIAS.to_owned(),
        market,
        product: Product::Spot,
        mode: Mode::Demo,
        request_id: "req-meritz-guard".to_owned(),
    }
}

#[test]
fn approved_prod_handle_is_refused_by_order_reconcile_with_zero_http() -> TestResult {
    // Positive control: the approval really opens the official host for ordinary reads.
    assert!(validate_meritz_read_origin(MeritzEnv::Prod, MERITZ_PROD_BASE_URL, true).is_ok());
    let broker = approved_prod_broker()?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let clock = FixedClock(UtcInstant::from_offset(
        OffsetDateTime::from_unix_timestamp(1_790_000_000)?,
    )?);
    let ledger = InMemoryLedger::default();
    for (market, symbol, order_id) in [
        (Market::Kr, "005930", "0000012345"),
        (Market::Us, "AAPL", "0000012346"),
    ] {
        let mut target = MeritzReconcileTarget::new(key(symbol, 2), order_id, symbol);
        for original in [None, Some(key(symbol, 1))] {
            target.original_intent_key = original;
            let deadline = Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")?;
            let outcome = rt.block_on(broker.meritz_reconcile_order(
                &scope(market),
                &target,
                &ledger,
                &clock,
                deadline,
            ));
            assert_eq!(
                outcome.err(),
                Some(ConnectorError::Unsupported {
                    reason: "meritz_prod_env_blocked".to_owned(),
                }),
                "{market:?}"
            );
        }
    }
    assert_eq!(broker.http_attempts(Venue::Meritz), Some(0));
    Ok(())
}
