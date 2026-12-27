//! An operator-approved official-host handle must never reach LS order reconciliation I/O.
use std::time::Duration;

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Secret,
};
use time::OffsetDateTime;

use crate::{
    adapters::ls::{
        env::{validate_read_origin, LsEnv, LS_PROD_BASE_URL},
        types::{LsConfig, LsReconcileTarget},
    },
    core::ReadOnly,
    test_support::InMemoryLedger,
    Broker, BrokerConfig, ConnectorError, IntentKey, Market, Mode, OrderSide, Product, Scope,
    Venue,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const ALIAS: &str = "acct-ls-guard";

fn approved_prod_broker() -> Result<Broker<ReadOnly>, ConnectorError> {
    let config = LsConfig::new(LS_PROD_BASE_URL, Secret::new("ls-guard-token".to_owned()))
        .with_env(LsEnv::Prod)
        .with_allow_overseas(true)
        .with_bound_account(ALIAS);
    Broker::read_only_with_operator_approval(BrokerConfig::new().with_ls(config), "TEST-1", "true")
}

fn key(symbol: &str, leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: "round-ls-guard".to_owned(),
        account_id: ALIAS.to_owned(),
        strategy_run_id: "strat-ls-guard".to_owned(),
        instrument_id: symbol.to_owned(),
        side: OrderSide::Buy,
        leg_seq,
    }
}

fn scope(market: Market) -> Scope {
    Scope {
        venue: Venue::Ls,
        account_ref: ALIAS.to_owned(),
        market,
        product: Product::Spot,
        mode: Mode::Demo,
        request_id: "req-ls-guard".to_owned(),
    }
}

#[test]
fn approved_prod_handle_is_refused_by_order_and_cancel_reconcile_with_zero_http() -> TestResult {
    // Positive control: the approval really opens the official host for ordinary reads.
    assert!(validate_read_origin(LsEnv::Prod, LS_PROD_BASE_URL, true).is_ok());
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
        // Leg 1 is the original order; leg 2 is a cancel link that resolves through the same function.
        for leg_seq in [1, 2] {
            let target = LsReconcileTarget::new(key(symbol, leg_seq), order_id, symbol);
            let deadline = Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")?;
            let outcome = rt.block_on(broker.ls_reconcile_order(
                &scope(market),
                &target,
                &ledger,
                &clock,
                deadline,
            ));
            assert_eq!(
                outcome.err(),
                Some(ConnectorError::Unsupported {
                    reason: "ls_live_mode_forbidden".to_owned(),
                }),
                "{market:?} leg {leg_seq}"
            );
        }
    }
    assert_eq!(broker.http_attempts(Venue::Ls), Some(0));
    Ok(())
}
