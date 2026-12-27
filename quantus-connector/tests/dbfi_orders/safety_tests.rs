use qb_types::{Currency, Price, Qty};
use quantus_connector::{
    DbfiConfig, DbfiEnv, DbfiNewOrderRequest, DbfiOrderClient, DbfiOrderError, DbfiOrderType,
    DbfiUsVenue, Market, Mode, OrderSide,
};

use crate::{
    ledger::{guard, intent, order_approval, policy, InMemoryDbfiLedger},
    server::{
        deadline, fixed_clock, runtime, scope, unlocked_config, OrderLoopbackServer, TestResult,
    },
};

#[test]
fn dbfi_prod_host_demo_verified_and_dry_run_locks_zero_claims_zero_http() -> TestResult {
    assert!(matches!(
        DbfiOrderClient::new(DbfiConfig::new("http://127.0.0.1:8080").with_env(DbfiEnv::Prod)),
        Err(DbfiOrderError::PreSendRejected { .. })
    ));
    assert!(matches!(
        DbfiOrderClient::new(DbfiConfig::new("https://openapi.dbsec.co.kr:8443")),
        Err(DbfiOrderError::PreSendRejected { .. })
    ));
    assert!(matches!(
        DbfiOrderClient::new(DbfiConfig::new("https://api.db-fi.com")),
        Err(DbfiOrderError::PreSendRejected { .. })
    ));

    let (clock, now) = fixed_clock()?;
    let server = OrderLoopbackServer::start(Vec::new())?;
    let ledger = InMemoryDbfiLedger::new();
    let rt = runtime()?;
    let kr = scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, "10000000")?;
    let key = intent("005930", OrderSide::Buy, 1);
    let req = DbfiNewOrderRequest {
        symbol: "005930".to_owned(),
        side: OrderSide::Buy,
        order_type: DbfiOrderType::Limit,
        quantity: Qty::parse("1")?,
        price: Some(Price::parse("70000", Currency::new("KRW")?)?),
        kr_venue: None,
        us_venue: None,
    };
    let app = order_approval(&kr, &key, &req, None, 1, now)?;

    let dry = DbfiOrderClient::new(DbfiConfig::new(&server.origin).with_demo_verified(true))?;
    assert!(matches!(
        rt.block_on(dry.submit_order(
            &guard(&pol, &app, &key, &kr, None),
            &req,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(DbfiOrderError::PolicyRejected { .. })
    ));
    let unverified = DbfiOrderClient::new(DbfiConfig::new(&server.origin).with_dry_run(false))?;
    assert!(matches!(
        rt.block_on(unverified.submit_order(
            &guard(&pol, &app, &key, &kr, None),
            &req,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(DbfiOrderError::PreSendRejected { .. })
    ));
    let ok_client = DbfiOrderClient::new(unlocked_config(&server.origin, false))?;
    let live_scope = scope(Market::Kr, Mode::Live);
    let live_pol = policy(Market::Kr, Mode::Live, 1, "10000000")?;
    assert!(matches!(
        rt.block_on(ok_client.submit_order(
            &guard(&live_pol, &app, &key, &live_scope, None),
            &req,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(DbfiOrderError::PreSendRejected { .. })
    ));
    assert_eq!(ledger.claim_calls(), 0);
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn dbfi_us_order_safety_locks_zero_claims_zero_http() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let server = OrderLoopbackServer::start(Vec::new())?;
    let ledger = InMemoryDbfiLedger::new();
    let rt = runtime()?;
    let us = scope(Market::Us, Mode::Demo);
    let pol = policy(Market::Us, Mode::Demo, 1, "50000")?;
    let key = intent("AAPL", OrderSide::Buy, 1);

    let limit_req = DbfiNewOrderRequest {
        symbol: "AAPL".to_owned(),
        side: OrderSide::Buy,
        order_type: DbfiOrderType::Limit,
        quantity: Qty::parse("1")?,
        price: Some(Price::parse("180.50", Currency::new("USD")?)?),
        kr_venue: None,
        us_venue: Some(DbfiUsVenue::Nasd),
    };
    let app = order_approval(&us, &key, &limit_req, None, 1, now)?;
    let no_us = DbfiOrderClient::new(unlocked_config(&server.origin, false))?;
    assert!(matches!(
        rt.block_on(no_us.submit_order(
            &guard(&pol, &app, &key, &us, None),
            &limit_req,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(DbfiOrderError::PreSendRejected { .. })
    ));
    let no_venue_client = DbfiOrderClient::new(
        DbfiConfig::new(&server.origin)
            .with_demo_verified(true)
            .with_dry_run(false)
            .with_allow_overseas(true),
    )?;
    let no_venue_req = DbfiNewOrderRequest {
        us_venue: None,
        ..limit_req.clone()
    };
    let app2 = order_approval(&us, &key, &no_venue_req, None, 1, now)?;
    assert!(matches!(
        rt.block_on(no_venue_client.submit_order(
            &guard(&pol, &app2, &key, &us, None),
            &no_venue_req,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(DbfiOrderError::PreSendRejected { .. })
    ));
    let ref_usd = Price::parse("180.50", Currency::new("USD")?)?;
    let mkt_req = DbfiNewOrderRequest {
        order_type: DbfiOrderType::Market,
        price: None,
        ..limit_req
    };
    let app3 = order_approval(&us, &key, &mkt_req, Some(&ref_usd), 1, now)?;
    let us_client = DbfiOrderClient::new(unlocked_config(&server.origin, true))?;
    assert!(matches!(
        rt.block_on(us_client.submit_order(
            &guard(&pol, &app3, &key, &us, Some(&ref_usd)),
            &mkt_req,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(DbfiOrderError::PreSendRejected { .. })
    ));
    assert_eq!(ledger.claim_calls(), 0);
    assert!(server.finish()?.is_empty());
    Ok(())
}
