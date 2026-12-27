//! An operator-approved official-host NH handle must never reach NH reconciliation I/O.
use std::time::Duration;

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Price, Qty, Secret,
};
use time::OffsetDateTime;

use crate::{
    adapters::nh::{
        auth::NhCredentials,
        env::{
            validate_read_origins, NhBrand, NhEnv, NH_API_BASE_URL, NH_MOCK_BASE_URL,
            NH_N2_API_BASE_URL, NH_N2_MOCK_BASE_URL,
        },
        types::{NhCancelReconcileTarget, NhConfig, NhReconcileTarget},
    },
    core::ReadOnly,
    test_support::InMemoryLedger,
    Broker, BrokerConfig, ConnectorError, IntentKey, Market, Mode, OrderSide, Product, Scope,
    Venue,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const ALIAS: &str = "acct-nh-guard";

fn approved_broker(
    env: NhEnv,
    brand: NhBrand,
    origin: &str,
    acct_type: &str,
) -> Result<Broker<ReadOnly>, ConnectorError> {
    let credentials = NhCredentials::new(
        Secret::new("nh-guard-app-key".to_owned()),
        Secret::new("nh-guard-access-token".to_owned()),
    );
    let config = NhConfig::new(origin, Secret::new("00000000000".to_owned()), credentials)
        .with_env(env)
        .with_brand(brand)
        .with_acct_type(acct_type)
        .with_allow_overseas(true)
        .with_bound_account_ref(ALIAS);
    Broker::read_only_with_operator_approval(BrokerConfig::new().with_nh(config), "TEST-1", "true")
}

fn key(symbol: &str, leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: "round-nh-guard".to_owned(),
        account_id: ALIAS.to_owned(),
        strategy_run_id: "strat-nh-guard".to_owned(),
        instrument_id: symbol.to_owned(),
        side: OrderSide::Buy,
        leg_seq,
    }
}

fn scope(market: Market) -> Scope {
    Scope {
        venue: Venue::Nh,
        account_ref: ALIAS.to_owned(),
        market,
        product: Product::Spot,
        mode: Mode::Demo,
        request_id: "req-nh-guard".to_owned(),
    }
}

fn parent(market: Market) -> Result<NhReconcileTarget, Box<dyn std::error::Error>> {
    Ok(match market {
        Market::Us => NhReconcileTarget::us(key("AAPL", 1), "us:0000012346", "AAPL"),
        Market::Kr | Market::Crypto => NhReconcileTarget::kr(
            key("005930", 1),
            "mkt:0000012345",
            "005930",
            OrderSide::Buy,
            Qty::parse("10")?,
            Price::parse("72000", Currency::new("KRW")?)?,
        ),
    })
}

fn assert_both_refused(broker: &Broker<ReadOnly>, markets: &[Market], reason: &str) -> TestResult {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let clock = FixedClock(UtcInstant::from_offset(
        OffsetDateTime::from_unix_timestamp(1_790_000_000)?,
    )?);
    let ledger = InMemoryLedger::default();
    let expected = Some(ConnectorError::Unsupported {
        reason: reason.to_owned(),
    });
    for market in markets {
        let target = parent(*market)?;
        let cancel = NhCancelReconcileTarget::new(key("cancel", 2), target.clone());
        let deadline = Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")?;
        let order = rt.block_on(broker.nh_reconcile_order(
            &scope(*market),
            &target,
            &ledger,
            &clock,
            deadline,
        ));
        assert_eq!(order.err(), expected, "order {market:?}");
        let deadline = Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")?;
        let cancelled = rt.block_on(broker.nh_reconcile_unknown_cancel(
            &scope(*market),
            &cancel,
            &ledger,
            &clock,
            deadline,
        ));
        assert_eq!(cancelled.err(), expected, "cancel {market:?}");
    }
    assert_eq!(broker.http_attempts(Venue::Nh), Some(0));
    Ok(())
}

#[test]
fn approved_prod_handle_is_refused_by_order_and_cancel_reconcile_with_zero_http() -> TestResult {
    for (brand, origin) in [
        (NhBrand::NhPlug, NH_API_BASE_URL),
        (NhBrand::N2Plug, NH_N2_API_BASE_URL),
    ] {
        // Positive control: the approval really opens the official host for ordinary reads.
        assert!(validate_read_origins(NhEnv::Prod, brand, origin, origin, true).is_ok());
        let broker = approved_broker(NhEnv::Prod, brand, origin, "01")?;
        assert_both_refused(&broker, &[Market::Kr, Market::Us], "nh_live_mode_forbidden")?;
    }
    Ok(())
}

#[test]
fn approved_official_mock_vendor_handle_is_refused_by_reconcile_with_zero_http() -> TestResult {
    for (brand, origin) in [
        (NhBrand::NhPlug, NH_MOCK_BASE_URL),
        (NhBrand::N2Plug, NH_N2_MOCK_BASE_URL),
    ] {
        assert!(validate_read_origins(NhEnv::Mock, brand, origin, origin, true).is_ok());
        let broker = approved_broker(NhEnv::Mock, brand, origin, "03")?;
        assert_both_refused(&broker, &[Market::Kr, Market::Us], "nh_prod_host_forbidden")?;
    }
    Ok(())
}
