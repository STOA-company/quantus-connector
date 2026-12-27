use qb_types::{Currency, Price, Qty};
use quantus_connector::{
    IntentKey, KiwoomCancelDispatchOutcome, KiwoomCancelOrderRequest, KiwoomCancelSubmitOutcome,
    KiwoomNewOrderRequest, KiwoomOrderClient, KiwoomOrderError, KiwoomOrderType, KiwoomUsVenue,
    KiwoomWriteProfile, LedgerState, Market, Mode, OrderSide,
};
use serde_json::{json, Value};

use crate::{
    kr_buy_req,
    ledger::{cancel_approval, guard, intent, order_approval, policy, InMemoryKiwoomLedger},
    server::{
        deadline, fixed_clock, json_reply, order_config, runtime, scope, OrderLoopbackServer,
        TestResult, VALID_FUTURE_EXPIRES_DT,
    },
};

fn submit_cancel(
    client: &KiwoomOrderClient,
    ledger: &InMemoryKiwoomLedger,
    market: Market,
    leg: u32,
    req: &KiwoomCancelOrderRequest,
) -> Result<KiwoomCancelSubmitOutcome, KiwoomOrderError> {
    let rt = match runtime() {
        Ok(r) => r,
        Err(_) => return Err(KiwoomOrderError::ClockFailure),
    };
    let (clock, now) = match fixed_clock() {
        Ok(c) => c,
        Err(_) => return Err(KiwoomOrderError::ClockFailure),
    };
    let sc = scope(market, Mode::Paper);
    let max_n = if market == Market::Kr {
        "500000"
    } else {
        "5000"
    };
    let pol = match policy(market, Mode::Paper, 1, max_n) {
        Ok(p) => p,
        Err(_) => return Err(KiwoomOrderError::ClockFailure),
    };
    let key = intent(&req.symbol, OrderSide::Buy, leg);
    let app = match cancel_approval(&sc, &key, req, 1, now) {
        Ok(a) => a,
        Err(_) => return Err(KiwoomOrderError::ClockFailure),
    };
    let dl = match deadline() {
        Ok(d) => d,
        Err(_) => return Err(KiwoomOrderError::ClockFailure),
    };
    rt.block_on(client.cancel_order(&guard(&pol, &app, &key, &sc), req, ledger, &clock, dl))
}

fn place_kr_order_into_ledger(
    client: &KiwoomOrderClient,
    ledger: &InMemoryKiwoomLedger,
) -> Result<IntentKey, Box<dyn std::error::Error>> {
    let rt = runtime()?;
    let (clock, now) = fixed_clock()?;
    let sc = scope(Market::Kr, Mode::Paper);
    let pol = policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let orig_key = intent("005930", OrderSide::Buy, 1);
    let buy_req = kr_buy_req()?;
    let buy_app = order_approval(&sc, &orig_key, &buy_req, 1, now)?;
    drop(rt.block_on(client.submit_order(
        &guard(&pol, &buy_app, &orig_key, &sc),
        &buy_req,
        ledger,
        &clock,
        deadline()?,
    ))?);
    assert!(matches!(
        ledger.snapshot(&orig_key).map(|r| r.state),
        Some(LedgerState::Accepted { ref vendor_id, .. }) if vendor_id == "0000140"
    ));
    Ok(orig_key)
}

#[test]
fn kr_kt10003_cancel_verifies_ledger_and_returns_cancel_pending_reconcile() -> TestResult {
    let server = OrderLoopbackServer::start(vec![
        json_reply(200, &json!({"ord_no": "0000140", "return_code": 0}), "")?,
        json_reply(
            200,
            &json!({"ord_no": "0000141", "cncl_qty": "+00000000001", "return_code": 0}),
            "",
        )?,
    ])?;
    let client = KiwoomOrderClient::new(order_config(
        &server.origin,
        KiwoomWriteProfile::CanonicalRest,
        Some(VALID_FUTURE_EXPIRES_DT),
    ))?;
    let ledger = InMemoryKiwoomLedger::new();
    let orig_key = place_kr_order_into_ledger(&client, &ledger)?;

    let bad = KiwoomCancelOrderRequest {
        order_id: "0000199".to_owned(),
        symbol: "005930".to_owned(),
        quantity: Qty::parse("1")?,
        us_venue: None,
        original_intent_key: orig_key.clone(),
    };
    assert_eq!(
        submit_cancel(&client, &ledger, Market::Kr, 2, &bad).err(),
        Some(KiwoomOrderError::PreSendRejected {
            reason: "kiwoom_cancel_order_id_mismatch".to_owned()
        })
    );
    assert_eq!(ledger.claim_calls(), 1);

    let cncl = KiwoomCancelOrderRequest {
        order_id: "0000140".to_owned(),
        symbol: "005930".to_owned(),
        quantity: Qty::parse("1")?,
        us_venue: None,
        original_intent_key: orig_key,
    };
    let out = submit_cancel(&client, &ledger, Market::Kr, 3, &cncl)?;
    assert!(matches!(
        out,
        KiwoomCancelSubmitOutcome::Dispatched {
            outcome: KiwoomCancelDispatchOutcome::CancelPendingReconcile {
                ref original_order_id,
                ref cancel_order_id,
                ..
            },
            record: Some(ref rec),
            ..
        } if original_order_id == "0000140"
            && cancel_order_id == "0000141"
            && matches!(rec.state, LedgerState::Unknown { ref reason, .. } if reason == "kiwoom_cancel_pending_reconcile")
    ));

    let seen = server.finish()?;
    let call = seen.get(1).ok_or("missing cancel call")?;
    assert_eq!(
        (seen.len(), call.path.as_str(), call.header("api-id")),
        (2, "/api/dostk/ordr", Some("kt10003"))
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&call.body)?,
        json!({"dmst_stex_tp": "KRX", "orig_ord_no": "0000140", "stk_cd": "005930", "cncl_qty": "1"})
    );
    Ok(())
}

fn place_us_nvda_into_ledger(
    client: &KiwoomOrderClient,
    ledger: &InMemoryKiwoomLedger,
) -> Result<IntentKey, Box<dyn std::error::Error>> {
    let rt = runtime()?;
    let (clock, now) = fixed_clock()?;
    let sc = scope(Market::Us, Mode::Paper);
    let pol = policy(Market::Us, Mode::Paper, 1, "5000")?;
    let buy_key = intent("NVDA", OrderSide::Buy, 1);
    let buy_req = KiwoomNewOrderRequest {
        symbol: "NVDA".to_owned(),
        side: OrderSide::Buy,
        order_type: KiwoomOrderType::Limit,
        quantity: Qty::parse("5")?,
        price: Some(Price::parse("200.0001", Currency::new("USD")?)?),
        us_venue: Some(KiwoomUsVenue::Nasdaq),
    };
    let buy_app = order_approval(&sc, &buy_key, &buy_req, 1, now)?;
    drop(rt.block_on(client.submit_order(
        &guard(&pol, &buy_app, &buy_key, &sc),
        &buy_req,
        ledger,
        &clock,
        deadline()?,
    ))?);
    Ok(buy_key)
}

#[test]
fn us_limit_order_and_full_only_cancel_rejects_partial_before_write_post() -> TestResult {
    let us_open = json!({
        "return_code": 0,
        "result_list": [{
            "ord_cntr_tp": "10", "ord_no": "000000282", "crnc_code": "USD",
            "stk_cd": "NVDA", "slby_tp": "2", "frgn_trde_tp": "00",
            "ord_qty": "5", "cntr_qty": "0", "ord_remnq": "5",
            "mdfy_qty": "0", "cncl_qty": "0", "ord_uv": "200.0001", "cntr_uv": "0.0000"
        }]
    });
    let server = OrderLoopbackServer::start(vec![
        json_reply(200, &json!({"return_code": 0, "ord_no": "000000282"}), "")?,
        json_reply(200, &us_open, "cont-yn: N\r\n")?,
        json_reply(200, &us_open, "cont-yn: N\r\n")?,
        json_reply(
            200,
            &json!({"return_code": 0, "ord_no": "000000285", "cncl_ord_qty": "5"}),
            "",
        )?,
    ])?;
    let client = KiwoomOrderClient::new(order_config(
        &server.origin,
        KiwoomWriteProfile::CanonicalRest,
        Some(VALID_FUTURE_EXPIRES_DT),
    ))?;
    let ledger = InMemoryKiwoomLedger::new();
    let buy_key = place_us_nvda_into_ledger(&client, &ledger)?;

    let partial = KiwoomCancelOrderRequest {
        order_id: "000000282".to_owned(),
        symbol: "NVDA".to_owned(),
        quantity: Qty::parse("2")?,
        us_venue: Some(KiwoomUsVenue::Nasdaq),
        original_intent_key: buy_key.clone(),
    };
    assert_eq!(
        submit_cancel(&client, &ledger, Market::Us, 2, &partial).err(),
        Some(KiwoomOrderError::PreSendRejected {
            reason: "kiwoom_us_partial_cancel_forbidden".to_owned()
        })
    );
    assert_eq!(ledger.claim_calls(), 1);

    let full = KiwoomCancelOrderRequest {
        order_id: "000000282".to_owned(),
        symbol: "NVDA".to_owned(),
        quantity: Qty::parse("5")?,
        us_venue: Some(KiwoomUsVenue::Nasdaq),
        original_intent_key: buy_key,
    };
    let out = submit_cancel(&client, &ledger, Market::Us, 3, &full)?;
    assert!(matches!(
        out,
        KiwoomCancelSubmitOutcome::Dispatched {
            outcome: KiwoomCancelDispatchOutcome::CancelPendingReconcile { ref cancel_order_id, .. },
            ..
        } if cancel_order_id == "000000285"
    ));

    let seen = server.finish()?;
    let call = seen.get(3).ok_or("missing ust20003")?;
    assert_eq!(
        (seen.len(), call.path.as_str(), call.header("api-id")),
        (4, "/api/us/ordr", Some("ust20003"))
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&call.body)?,
        json!({"stex_tp": "ND", "stk_cd": "NVDA", "orig_ord_no": "000000282"})
    );
    Ok(())
}
