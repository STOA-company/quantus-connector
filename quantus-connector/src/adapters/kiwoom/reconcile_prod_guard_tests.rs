//! An approved production handle reads balances. It must never reach order settlement.
use std::time::Duration;

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Secret,
};

use crate::{
    adapters::kiwoom::{
        env::{KiwoomEnv, KIWOOM_PROD_BASE_URL},
        types::{KiwoomConfig, KiwoomCredentials, KiwoomReconcileTarget},
    },
    test_support::InMemoryLedger,
    Broker, BrokerConfig, ConnectorError, IntentKey, Market, Mode, OrderSide, Product, Scope,
    Venue,
};

#[test]
fn approved_production_handle_is_refused_by_order_settlement_without_a_request(
) -> Result<(), Box<dyn std::error::Error>> {
    let creds = KiwoomCredentials::new(
        Secret::new("kw-guard-token".to_owned()),
        Secret::new("kw-guard-key".to_owned()),
    );
    let config = KiwoomConfig::new(KiwoomEnv::Prod, KIWOOM_PROD_BASE_URL, creds);
    let broker = Broker::read_only_with_operator_approval(
        BrokerConfig::new().with_kiwoom(config),
        "TEST-1",
        "true",
    )?;
    let account = "acct-kw-guard".to_owned();
    let scope = Scope {
        venue: Venue::Kiwoom,
        account_ref: account.clone(),
        market: Market::Kr,
        product: Product::Spot,
        mode: Mode::Demo,
        request_id: "kw-guard".to_owned(),
    };
    let key = IntentKey {
        round_id: "round-kw-guard".to_owned(),
        account_id: account,
        strategy_run_id: "strat-kw-guard".to_owned(),
        instrument_id: "005930".to_owned(),
        side: OrderSide::Buy,
        leg_seq: 1,
    };
    let target = KiwoomReconcileTarget::new(key, "0000139", "005930");
    let clock = FixedClock(UtcInstant::from_unix_timestamp(1_790_000_000)?);
    let end = Deadline::after(Duration::from_secs(3)).ok_or("deadline")?;
    let outcome = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(broker.kiwoom_reconcile_order(
            &scope,
            &target,
            &InMemoryLedger::default(),
            &clock,
            end,
        ));
    let reason = "kiwoom_live_mode_forbidden".to_owned();
    assert_eq!(outcome.err(), Some(ConnectorError::Unsupported { reason }));
    assert_eq!(broker.http_attempts(Venue::Kiwoom), Some(0));
    Ok(())
}
