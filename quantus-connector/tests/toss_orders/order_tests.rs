use qb_types::{time::FixedClock, Secret};
use quantus_connector::{
    toss_order_fingerprint, Broker, BrokerConfig, ConnectorError, LedgerState, Market, Mode,
    OrderSide, PolicySnapshot, Scope, TossConfig, TossCredentials, TossEnv, TossNewOrderRequest,
    TossOrderClient, TossOrderDispatchOutcome, TossOrderError, TossOrderSubmitOutcome,
    TossWriteGuard,
};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    ledger::{
        build_client, deadline, in_session_clock, intent, order_approval, policy, runtime, scope,
        TestLedger, TestResult,
    },
    server::{json_ok, MockTossOrderServer},
};

pub fn submit_order_once(
    client: &TossOrderClient,
    ledger: &TestLedger,
    sc: &Scope,
    pol: &PolicySnapshot,
    clock: &FixedClock,
    req: &TossNewOrderRequest,
    leg_seq: u32,
) -> Result<Result<TossOrderSubmitOutcome, TossOrderError>, Box<dyn std::error::Error>> {
    let rt = runtime()?;
    let key = intent(&sc.account_ref, &req.symbol, req.side, leg_seq);
    let appr = order_approval(sc, &key, req, pol.generation, clock.0)?;
    let guard = TossWriteGuard {
        policy: pol,
        approval: &appr,
        intent_key: &key,
        scope: sc,
    };
    Ok(rt.block_on(client.submit_order(&guard, req, ledger, clock, deadline()?)))
}

#[test]
fn kr_limit_kr_market_and_us_pilot_limit_serialize_exact_wire_without_reference_price() -> TestResult
{
    let server = MockTossOrderServer::start(vec![
        json_ok(r#"{"result":{"orderId":"kr-lim-1"}}"#),
        json_ok(r#"{"result":{"orderId":"kr-mkt-1"}}"#),
        json_ok(r#"{"result":{"orderId":"us-lim-1"}}"#),
    ])?;
    let client = build_client(&server.origin, true, false, false)?;
    let ledger = TestLedger::new();
    let clock = in_session_clock()?;

    let kr_sc = scope(Market::Kr, Mode::Demo);
    let kr_pol = policy(&kr_sc, "500000", "KRW", 1, clock.0)?;
    let r1 = TossNewOrderRequest::limit("005930", OrderSide::Buy, 2, Decimal::from(70_000));
    let o1 = submit_order_once(&client, &ledger, &kr_sc, &kr_pol, &clock, &r1, 1)??;
    assert!(matches!(
        o1,
        TossOrderSubmitOutcome::Dispatched {
            outcome: TossOrderDispatchOutcome::Accepted { ref order_id, .. },
            record: Some(ref rec),
            ..
        } if order_id == "kr-lim-1" && matches!(rec.state, LedgerState::Accepted { .. })
    ));

    let r2 = TossNewOrderRequest::market("005930", OrderSide::Sell, 2)
        .with_market_reference_price(Decimal::from(70_000));
    let r2_diff = TossNewOrderRequest::market("005930", OrderSide::Sell, 2)
        .with_market_reference_price(Decimal::from(71_000));
    assert_ne!(
        toss_order_fingerprint(&kr_sc, &r2)?,
        toss_order_fingerprint(&kr_sc, &r2_diff)?
    );
    let o2 = submit_order_once(&client, &ledger, &kr_sc, &kr_pol, &clock, &r2, 2)??;
    assert!(matches!(
        o2,
        TossOrderSubmitOutcome::Dispatched {
            outcome: TossOrderDispatchOutcome::Accepted { ref order_id, .. },
            ..
        } if order_id == "kr-mkt-1"
    ));

    let us_sc = scope(Market::Us, Mode::Demo);
    let us_pol = policy(&us_sc, "500", "USD", 1, clock.0)?;
    let r3 = TossNewOrderRequest::limit("F", OrderSide::Sell, 2, Decimal::from_str_exact("13.12")?);
    let o3 = submit_order_once(&client, &ledger, &us_sc, &us_pol, &clock, &r3, 3)??;
    assert!(matches!(
        o3,
        TossOrderSubmitOutcome::Dispatched {
            outcome: TossOrderDispatchOutcome::Accepted { ref order_id, .. },
            ..
        } if order_id == "us-lim-1"
    ));

    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 3);
    assert!(reqs
        .iter()
        .all(crate::server::CapturedReq::has_valid_toss_headers));
    let mkt_body: Value = serde_json::from_slice(&reqs.get(1).ok_or("missing req 1")?.raw_body)?;
    assert_eq!(
        mkt_body.get("orderType").and_then(Value::as_str),
        Some("MARKET")
    );
    assert_eq!(
        mkt_body.get("timeInForce").and_then(Value::as_str),
        Some("DAY")
    );
    assert!(mkt_body.get("price").is_none());
    assert!(mkt_body.get("market_reference_price").is_none());
    assert!(mkt_body.get("marketReferencePrice").is_none());
    Ok(())
}

#[test]
fn kr_validation_and_policy_limits_reject_pre_send_with_zero_http_and_claim() -> TestResult {
    let server = MockTossOrderServer::start(vec![])?;
    let client = build_client(&server.origin, true, true, false)?;
    let ledger = TestLedger::new();
    let clock = in_session_clock()?;
    let kr_sc = scope(Market::Kr, Mode::Demo);
    let kr_pol = policy(&kr_sc, "100000", "KRW", 1, clock.0)?;

    let r1 = TossNewOrderRequest::limit(
        "005930",
        OrderSide::Buy,
        1,
        Decimal::from_str_exact("70000.5")?,
    );
    assert!(matches!(
        submit_order_once(&client, &ledger, &kr_sc, &kr_pol, &clock, &r1, 1)?,
        Err(TossOrderError::PreSendRejected { ref reason }) if reason == "toss_kr_limit_price_must_be_integer"
    ));
    let r2 = TossNewOrderRequest::market("005930", OrderSide::Buy, 1);
    assert!(matches!(
        submit_order_once(&client, &ledger, &kr_sc, &kr_pol, &clock, &r2, 2)?,
        Err(TossOrderError::PolicyRejected { ref reason }) if reason == "toss_market_reference_price_required"
    ));
    let r3 = TossNewOrderRequest::market("005930", OrderSide::Buy, 2)
        .with_market_reference_price(Decimal::from(70_000));
    assert!(matches!(
        submit_order_once(&client, &ledger, &kr_sc, &kr_pol, &clock, &r3, 3)?,
        Err(TossOrderError::PolicyRejected { ref reason }) if reason == "policy_notional_limit_exceeded"
    ));
    let usd_pol = policy(&kr_sc, "100000", "USD", 1, clock.0)?;
    let r4 = TossNewOrderRequest::limit("005930", OrderSide::Buy, 1, Decimal::from(70_000));
    assert!(matches!(
        submit_order_once(&client, &ledger, &kr_sc, &usd_pol, &clock, &r4, 4)?,
        Err(TossOrderError::PolicyRejected { ref reason }) if reason == "policy_notional_currency_mismatch"
    ));

    assert_eq!(ledger.claim_calls(), 0);
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn mock_env_enforces_strict_host_allowlist_blocking_prod_trailing_dot_and_external_ip() -> TestResult
{
    let creds = || TossCredentials::new(Secret::new("synth-toss-allowlist-tok".to_owned()));
    let forbidden_hosts = [
        "https://api.tossinvest.com",
        "https://api.toss.im",
        "https://api.tossinvest.com.",
        "https://toss.local.",
        "https://toss.mock.invalid.",
        "https://localhost.",
        "http://127.0.0.1.",
        "https://203.0.113.10",
        "https://203.0.113.1:8443",
        "https://[2001:db8::1]:8443",
        "https://mock.toss.local",
        "https://mock.invalid",
        "https://fixture.local",
        "https://127.0.0.2:8080",
        "https://evil.localhost",
    ];
    for origin in forbidden_hosts {
        let cfg_read = TossConfig::new(TossEnv::Mock, origin, creds(), 7);
        assert!(
            matches!(
                Broker::read_only(BrokerConfig::new().with_toss(cfg_read)),
                Err(ConnectorError::InvalidConfig { ref reason })
                    if reason == "toss_forbidden_origin_host"
            ),
            "expected read rejection for {origin}"
        );
        let cfg_write = TossConfig::new(TossEnv::Mock, origin, creds(), 7).with_dry_run(false);
        assert!(
            matches!(
                TossOrderClient::new(cfg_write),
                Err(TossOrderError::InvalidConfig { ref reason })
                    if reason == "toss_forbidden_origin_host"
            ),
            "expected write rejection for {origin}"
        );
    }

    let allowed_hosts = [
        "http://127.0.0.1:18080",
        "https://localhost:8443",
        "https://[::1]:8443",
        "https://toss.mock.invalid",
        "https://sub.toss.mock.invalid",
    ];
    for origin in allowed_hosts {
        let cfg_read = TossConfig::new(TossEnv::Mock, origin, creds(), 7);
        Broker::read_only(BrokerConfig::new().with_toss(cfg_read))?;
        let cfg_write = TossConfig::new(TossEnv::Mock, origin, creds(), 7);
        drop(TossOrderClient::new(cfg_write)?);
    }
    Ok(())
}
