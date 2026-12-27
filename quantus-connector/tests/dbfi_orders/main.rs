mod fault_tests;
mod ledger;
mod safety_tests;
mod server;

use qb_types::{Currency, Price, Qty};
use quantus_connector::{
    DbfiCancelDispatchOutcome, DbfiCancelOrderRequest, DbfiCancelSubmitOutcome,
    DbfiNewOrderRequest, DbfiOrderClient, DbfiOrderDispatchOutcome, DbfiOrderError,
    DbfiOrderSubmitOutcome, DbfiOrderType, DbfiUsVenue, LedgerState, Market, Mode, OrderSide,
};
use serde_json::{json, Value};

use crate::{
    ledger::{cancel_approval, guard, intent, order_approval, policy, InMemoryDbfiLedger},
    server::{
        deadline, fixed_clock, json_reply, runtime, scope, unlocked_config, OrderLoopbackServer,
        TestResult, TEST_TOKEN,
    },
};

fn kr_order_req(
    side: OrderSide,
    order_type: DbfiOrderType,
    qty: &str,
    price: Option<&str>,
) -> Result<DbfiNewOrderRequest, Box<dyn std::error::Error>> {
    let parsed_price = match price {
        Some(p) => Some(Price::parse(p, Currency::new("KRW")?)?),
        None => None,
    };
    Ok(DbfiNewOrderRequest {
        symbol: "005930".to_owned(),
        side,
        order_type,
        quantity: Qty::parse(qty)?,
        price: parsed_price,
        kr_venue: None,
        us_venue: None,
    })
}

#[test]
fn dbfi_kr_limit_and_market_orders_wire_contract() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let server = OrderLoopbackServer::start(vec![
        json_reply(200, &json!({"rsp_cd": "00000", "Out": {"OrdNo": 1001}}))?,
        json_reply(200, &json!({"rsp_cd": "00000", "Out": {"OrdNo": 1002}}))?,
    ])?;
    let client = DbfiOrderClient::new(unlocked_config(&server.origin, false))?;
    assert!(!format!("{client:?}").contains(TEST_TOKEN));
    let ledger = InMemoryDbfiLedger::new();
    let rt = runtime()?;
    let kr_scope = scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, "10000000")?;

    let k1 = intent("005930", OrderSide::Buy, 1);
    let req1 = kr_order_req(OrderSide::Buy, DbfiOrderType::Limit, "2", Some("70000"))?;
    let app1 = order_approval(&kr_scope, &k1, &req1, None, 1, now)?;
    let r1 = rt.block_on(client.submit_order(
        &guard(&pol, &app1, &k1, &kr_scope, None),
        &req1,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        r1,
        DbfiOrderSubmitOutcome::Dispatched {
            outcome: DbfiOrderDispatchOutcome::Accepted(ref rec),
            ..
        } if rec.order_id == "1001"
    ));

    let ref_price = Price::parse("71000", Currency::new("KRW")?)?;
    let k2 = intent("005930", OrderSide::Sell, 2);
    let req2 = kr_order_req(OrderSide::Sell, DbfiOrderType::Market, "1", None)?;
    let app2 = order_approval(&kr_scope, &k2, &req2, Some(&ref_price), 1, now)?;
    let r2 = rt.block_on(client.submit_order(
        &guard(&pol, &app2, &k2, &kr_scope, Some(&ref_price)),
        &req2,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        r2,
        DbfiOrderSubmitOutcome::Dispatched {
            outcome: DbfiOrderDispatchOutcome::Accepted(ref rec),
            ..
        } if rec.order_id == "1002" && rec.price.is_none()
    ));

    let captured = server.finish()?;
    assert_eq!(captured.len(), 2);
    let mkt_raw = &captured.get(1).ok_or("missing")?.body;
    let mkt_body: Value = serde_json::from_slice(mkt_raw)?;
    assert_eq!(
        mkt_body.get("In").and_then(|v| v.get("OrdprcPtnCode")),
        Some(&json!("03"))
    );
    assert_eq!(
        mkt_body.get("In").and_then(|v| v.get("OrdPrc")),
        Some(&json!(0))
    );
    assert!(!String::from_utf8_lossy(mkt_raw).contains("71000"));
    Ok(())
}

#[test]
fn dbfi_kr_close_order_policy_lock_and_code_81_wire() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let server = OrderLoopbackServer::start(vec![json_reply(
        200,
        &json!({"rsp_cd": "00000", "Out": {"OrdNo": 1003}}),
    )?])?;
    let ledger = InMemoryDbfiLedger::new();
    let rt = runtime()?;
    let kr_scope = scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, "10000000")?;
    let ref_price = Price::parse("71000", Currency::new("KRW")?)?;
    let key = intent("005930", OrderSide::Buy, 3);
    let req = kr_order_req(OrderSide::Buy, DbfiOrderType::Close, "1", None)?;
    let app = order_approval(&kr_scope, &key, &req, Some(&ref_price), 1, now)?;

    let locked = DbfiOrderClient::new(unlocked_config(&server.origin, false))?;
    assert!(matches!(
        rt.block_on(locked.submit_order(
            &guard(&pol, &app, &key, &kr_scope, Some(&ref_price)),
            &req,
            &ledger,
            &clock,
            deadline()?,
        )),
        Err(DbfiOrderError::PolicyRejected { .. })
    ));
    assert_eq!(ledger.claim_calls(), 0);

    let allowed =
        DbfiOrderClient::new(unlocked_config(&server.origin, false).with_allow_close_orders(true))?;
    let ok = rt.block_on(allowed.submit_order(
        &guard(&pol, &app, &key, &kr_scope, Some(&ref_price)),
        &req,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        ok,
        DbfiOrderSubmitOutcome::Dispatched {
            outcome: DbfiOrderDispatchOutcome::Accepted(ref rec),
            ..
        } if rec.order_id == "1003"
    ));
    let captured = server.finish()?;
    assert_eq!(captured.len(), 1);
    let body: Value = serde_json::from_slice(&captured.first().ok_or("missing")?.body)?;
    assert_eq!(
        body.get("In").and_then(|v| v.get("OrdprcPtnCode")),
        Some(&json!("81"))
    );
    assert_eq!(
        body.get("In").and_then(|v| v.get("OrdPrc")),
        Some(&json!(0))
    );
    Ok(())
}

#[test]
fn dbfi_kr_cancel_uses_separate_endpoint_and_checks_original_ledger() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let server = OrderLoopbackServer::start(vec![
        json_reply(200, &json!({"rsp_cd": "00000", "Out": {"OrdNo": 1001}}))?,
        json_reply(200, &json!({"rsp_cd": "00000", "Out": {"OrdNo": 2001}}))?,
    ])?;
    let client = DbfiOrderClient::new(unlocked_config(&server.origin, false))?;
    let ledger = InMemoryDbfiLedger::new();
    let rt = runtime()?;
    let kr_scope = scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, "10000000")?;

    let orig_key = intent("005930", OrderSide::Buy, 1);
    let orig_req = kr_order_req(OrderSide::Buy, DbfiOrderType::Limit, "2", Some("70000"))?;
    let orig_app = order_approval(&kr_scope, &orig_key, &orig_req, None, 1, now)?;
    drop(rt.block_on(client.submit_order(
        &guard(&pol, &orig_app, &orig_key, &kr_scope, None),
        &orig_req,
        &ledger,
        &clock,
        deadline()?,
    ))?);

    let bad_key = intent("005930", OrderSide::Buy, 8);
    let bad_req = DbfiCancelOrderRequest {
        order_id: "1001".to_owned(),
        symbol: "005930".to_owned(),
        quantity: Qty::parse("3")?,
        kr_venue: None,
        us_venue: None,
        original_intent_key: orig_key,
    };
    let bad_app = cancel_approval(&kr_scope, &bad_key, &bad_req, 1, now)?;
    assert!(matches!(
        rt.block_on(client.cancel_order(
            &guard(&pol, &bad_app, &bad_key, &kr_scope, None),
            &bad_req,
            &ledger,
            &clock,
            deadline()?,
        )),
        Err(DbfiOrderError::PreSendRejected { .. })
    ));

    let cancel_key = intent("005930", OrderSide::Buy, 9);
    let cancel_req = DbfiCancelOrderRequest {
        quantity: Qty::parse("2")?,
        ..bad_req
    };
    let cancel_app = cancel_approval(&kr_scope, &cancel_key, &cancel_req, 1, now)?;
    let res = rt.block_on(client.cancel_order(
        &guard(&pol, &cancel_app, &cancel_key, &kr_scope, None),
        &cancel_req,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        res,
        DbfiCancelSubmitOutcome::Dispatched {
            outcome: DbfiCancelDispatchOutcome::CancelPendingReconcile { ref cancel_order_id, .. },
            ..
        } if cancel_order_id == "2001"
    ));
    assert!(matches!(
        ledger.snapshot(&cancel_key).ok_or("missing")?.state,
        LedgerState::Unknown { .. }
    ));

    let captured = server.finish()?;
    assert_eq!(captured.len(), 2);
    assert_eq!(
        captured.get(1).map(|r| r.path.as_str()),
        Some("/api/v1/trading/kr-stock/order-cancel")
    );
    let cncl_body: Value = serde_json::from_slice(&captured.get(1).ok_or("missing")?.body)?;
    assert_eq!(
        cncl_body,
        json!({"In": {"OrgOrdNo": 1001, "IsuNo": "005930", "OrdQty": 2}})
    );
    Ok(())
}

#[test]
fn dbfi_us_order_and_single_endpoint_cancel_code_separation() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let server = OrderLoopbackServer::start(vec![
        json_reply(200, &json!({"rsp_cd": "00000", "Out": {"OrdNo": 66666}}))?,
        json_reply(200, &json!({"rsp_cd": "00000", "Out": {"OrdNo": 77777}}))?,
    ])?;
    let client = DbfiOrderClient::new(unlocked_config(&server.origin, true))?;
    let ledger = InMemoryDbfiLedger::new();
    let rt = runtime()?;
    let us_scope = scope(Market::Us, Mode::Demo);
    let pol = policy(Market::Us, Mode::Demo, 1, "50000")?;

    let buy_key = intent("AAPL", OrderSide::Buy, 1);
    let buy_req = DbfiNewOrderRequest {
        symbol: "AAPL".to_owned(),
        side: OrderSide::Buy,
        order_type: DbfiOrderType::Limit,
        quantity: Qty::parse("5")?,
        price: Some(Price::parse("180.50", Currency::new("USD")?)?),
        kr_venue: None,
        us_venue: Some(DbfiUsVenue::Nasd),
    };
    let buy_app = order_approval(&us_scope, &buy_key, &buy_req, None, 1, now)?;
    drop(rt.block_on(client.submit_order(
        &guard(&pol, &buy_app, &buy_key, &us_scope, None),
        &buy_req,
        &ledger,
        &clock,
        deadline()?,
    ))?);

    let cancel_key = intent("AAPL", OrderSide::Buy, 2);
    let cancel_req = DbfiCancelOrderRequest {
        order_id: "66666".to_owned(),
        symbol: "AAPL".to_owned(),
        quantity: Qty::parse("5")?,
        kr_venue: None,
        us_venue: Some(DbfiUsVenue::Nasd),
        original_intent_key: buy_key,
    };
    let cancel_app = cancel_approval(&us_scope, &cancel_key, &cancel_req, 1, now)?;
    let cancel_res = rt.block_on(client.cancel_order(
        &guard(&pol, &cancel_app, &cancel_key, &us_scope, None),
        &cancel_req,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        cancel_res,
        DbfiCancelSubmitOutcome::Dispatched {
            outcome: DbfiCancelDispatchOutcome::CancelPendingReconcile { ref cancel_order_id, .. },
            ..
        } if cancel_order_id == "77777"
    ));

    let captured = server.finish()?;
    assert_us_wire_separation(&captured)
}

fn assert_us_wire_separation(captured: &[server::CapturedHttp]) -> TestResult {
    assert_eq!(captured.len(), 2);
    let buy = captured.first().ok_or("missing buy")?;
    let cancel = captured.get(1).ok_or("missing cancel")?;
    assert_eq!(buy.method, "POST");
    assert_eq!(buy.path, "/api/v1/trading/overseas-stock/order");
    assert_eq!(cancel.path, "/api/v1/trading/overseas-stock/order");
    assert_eq!(
        buy.header("authorization"),
        Some("Bearer synth-dbfi-order-bearer-secret")
    );
    let buy_wire: Value = serde_json::from_slice(&buy.body)?;
    assert_eq!(
        buy_wire.get("In").and_then(|v| v.get("OrdTrdTpCode")),
        Some(&json!("0"))
    );
    assert_eq!(
        buy_wire.get("In").and_then(|v| v.get("OrgOrdNo")),
        Some(&json!(0))
    );
    let cncl_wire: Value = serde_json::from_slice(&cancel.body)?;
    assert_eq!(
        cncl_wire.get("In").and_then(|v| v.get("OrdTrdTpCode")),
        Some(&json!("2"))
    );
    assert_eq!(
        cncl_wire.get("In").and_then(|v| v.get("OrgOrdNo")),
        Some(&json!(66666))
    );
    Ok(())
}
