use quantus_connector::{
    Mode, OkxNewOrderRequest, OkxOrderClient, OkxOrderDispatchOutcome, OkxOrderError,
    OkxOrderRowOutcome, OkxOrderSubmitOutcome, OkxOrderType, OkxSpotTgtCcy, OkxWriteGuard,
    OrderSide, PolicySnapshot, Product, Scope,
};
use serde_json::Value;

use crate::{
    ledger::{okx_batch_approval, okx_intent, okx_order_approval, okx_policy, InMemoryOrderLedger},
    server::{MockOkxOrderServer, ServerReply, TEST_BROKER_CODE},
    wire_tests::{
        api_client, config_reply, deadline, dec, fixed_clock, okx_scope, runtime, single_ack,
        spot_order, swap_order,
    },
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

pub fn spot_base_market(
    sz: &str,
    ref_px: Option<&str>,
    cl_ord_id: &str,
) -> Result<OkxNewOrderRequest, Box<dyn std::error::Error>> {
    let mut req = spot_order(
        OrderSide::Buy,
        OkxOrderType::Market,
        sz,
        None,
        Some(OkxSpotTgtCcy::BaseCcy),
        cl_ord_id,
    )?;
    req.market_reference_px = ref_px.map(dec).transpose()?;
    Ok(req)
}

pub fn swap_market(
    sz: &str,
    ref_px: Option<&str>,
    cl_ord_id: &str,
) -> Result<OkxNewOrderRequest, Box<dyn std::error::Error>> {
    let mut req = swap_order(
        OkxOrderType::Market,
        None,
        false,
        Some(cl_ord_id),
        Vec::new(),
    )?;
    req.sz = dec(sz)?;
    req.market_reference_px = ref_px.map(dec).transpose()?;
    Ok(req)
}

pub fn submit_single(
    client: &OkxOrderClient,
    ledger: &InMemoryOrderLedger,
    scope: &Scope,
    policy: &PolicySnapshot,
    req: &OkxNewOrderRequest,
    leg_seq: u32,
) -> Result<Result<OkxOrderSubmitOutcome, OkxOrderError>, Box<dyn std::error::Error>> {
    let clock = fixed_clock()?;
    let key = okx_intent(&scope.account_ref, &req.inst_id, req.side, leg_seq);
    let app = okx_order_approval(scope, &key, req, policy.generation)?;
    let guard = OkxWriteGuard {
        policy,
        approval: &app,
        intent_key: &key,
        scope,
    };
    Ok(runtime()?.block_on(client.submit_order(&guard, req, None, ledger, &clock, deadline()?)))
}

fn submit_batch(
    client: &OkxOrderClient,
    ledger: &InMemoryOrderLedger,
    scope: &Scope,
    policy: &PolicySnapshot,
    reqs: &[OkxNewOrderRequest],
    leg_seq: u32,
) -> Result<Result<OkxOrderSubmitOutcome, OkxOrderError>, Box<dyn std::error::Error>> {
    let clock = fixed_clock()?;
    let inst = reqs.first().map_or("BTC-USDT-SWAP", |r| r.inst_id.as_str());
    let key = okx_intent(&scope.account_ref, inst, OrderSide::Buy, leg_seq);
    let app = okx_batch_approval(scope, &key, reqs, policy.generation)?;
    let guard = OkxWriteGuard {
        policy,
        approval: &app,
        intent_key: &key,
        scope,
    };
    Ok(runtime()?.block_on(client.submit_batch_orders(
        &guard,
        reqs,
        None,
        ledger,
        &clock,
        deadline()?,
    )))
}

pub fn policy_err(reason: &str) -> Result<OkxOrderSubmitOutcome, OkxOrderError> {
    Err(OkxOrderError::PolicyRejected {
        reason: reason.to_owned(),
    })
}

pub fn pre_send_err(reason: &str) -> Result<OkxOrderSubmitOutcome, OkxOrderError> {
    Err(OkxOrderError::PreSendRejected {
        reason: reason.to_owned(),
    })
}

fn assert_wire_has_no_reference_px(body: &Value) {
    assert!(body.get("market_reference_px").is_none());
    assert!(body.get("marketReferencePx").is_none());
    assert!(body.get("px").is_none());
}

#[test]
fn spot_base_ccy_market_enforces_sz_times_reference_px_and_omits_wire_key() -> TestResult {
    let scope = okx_scope(Product::Spot, Mode::Demo);
    let policy = okx_policy(&scope, "500000", 1)?;
    let ledger = InMemoryOrderLedger::new();

    let zero_server = MockOkxOrderServer::start(Vec::new())?;
    let zero_client = api_client(&zero_server.origin, Some(TEST_BROKER_CODE))?;
    let over_req = spot_base_market("10", Some("70000"), "spbaseover")?;
    assert_eq!(
        submit_single(&zero_client, &ledger, &scope, &policy, &over_req, 1)?,
        policy_err("policy_notional_limit_exceeded")
    );
    assert!(zero_server.finish()?.is_empty());

    let ok_server =
        MockOkxOrderServer::start(vec![config_reply(Some("1")), single_ack("ord-sp2", "spok")])?;
    let ok_client = api_client(&ok_server.origin, Some(TEST_BROKER_CODE))?;
    let ok_req = spot_base_market("2", Some("70000"), "spok")?;
    let out = submit_single(&ok_client, &ledger, &scope, &policy, &ok_req, 2)??;
    assert!(matches!(
        out,
        OkxOrderSubmitOutcome::Dispatched {
            outcome: OkxOrderDispatchOutcome::Single(OkxOrderRowOutcome::Accepted {
                ref ord_id,
                ..
            }),
            ..
        } if ord_id == "ord-sp2"
    ));

    let seen = ok_server.finish()?;
    let posts: Vec<_> = seen
        .iter()
        .filter(|r| r.method == "POST" && r.path == "/api/v5/trade/order")
        .collect();
    assert_eq!(posts.len(), 1);
    let post = posts.first().ok_or("missing spot market post")?;
    assert!(post.api_sig_valid);
    let body: Value = serde_json::from_slice(&post.raw_body)?;
    assert_eq!(body.get("tgtCcy").and_then(Value::as_str), Some("base_ccy"));
    assert_eq!(body.get("sz").and_then(Value::as_str), Some("2"));
    assert_eq!(
        body.get("tag").and_then(Value::as_str),
        Some(TEST_BROKER_CODE)
    );
    assert_wire_has_no_reference_px(&body);
    Ok(())
}

#[test]
fn swap_market_enforces_sz_times_reference_px_and_omits_wire_key() -> TestResult {
    let scope = okx_scope(Product::Linear, Mode::Paper);
    let policy = okx_policy(&scope, "500000", 2)?;
    let ledger = InMemoryOrderLedger::new();
    let server = MockOkxOrderServer::start(vec![single_ack("ord-sw2", "swok")])?;
    let client = api_client(&server.origin, Some(TEST_BROKER_CODE))?;

    let over_req = swap_market("10", Some("70000"), "swover")?;
    assert_eq!(
        submit_single(&client, &ledger, &scope, &policy, &over_req, 1)?,
        policy_err("policy_notional_limit_exceeded")
    );
    let ok_req = swap_market("2", Some("70000"), "swok")?;
    let out = submit_single(&client, &ledger, &scope, &policy, &ok_req, 2)??;
    assert!(matches!(
        out,
        OkxOrderSubmitOutcome::Dispatched {
            outcome: OkxOrderDispatchOutcome::Single(OkxOrderRowOutcome::Accepted {
                ref ord_id,
                ..
            }),
            ..
        } if ord_id == "ord-sw2"
    ));

    let seen = server.finish()?;
    assert_eq!(seen.len(), 1);
    let post = seen.first().ok_or("missing swap market post")?;
    assert_eq!(post.path, "/api/v5/trade/order");
    assert!(post.api_sig_valid);
    let body: Value = serde_json::from_slice(&post.raw_body)?;
    assert_eq!(body.get("ordType").and_then(Value::as_str), Some("market"));
    assert_eq!(body.get("sz").and_then(Value::as_str), Some("2"));
    assert_eq!(
        body.get("tag").and_then(Value::as_str),
        Some(TEST_BROKER_CODE)
    );
    assert_wire_has_no_reference_px(&body);
    Ok(())
}

#[test]
fn spot_quote_ccy_market_and_batch_sum_enforce_max_notional() -> TestResult {
    let server = MockOkxOrderServer::start(vec![ServerReply::Json {
        status: 200,
        body: r#"{"code":"0","msg":"","data":[{"ordId":"b1","clOrdId":"bok1","sCode":"0","sMsg":""},{"ordId":"b2","clOrdId":"bok2","sCode":"0","sMsg":""}]}"#.to_owned(),
    }])?;
    let client = api_client(&server.origin, Some(TEST_BROKER_CODE))?;
    let ledger = InMemoryOrderLedger::new();

    let spot = okx_scope(Product::Spot, Mode::Paper);
    let small_pol = okx_policy(&spot, "500", 1)?;
    for (idx, tgt_ccy) in [Some(OkxSpotTgtCcy::QuoteCcy), None]
        .into_iter()
        .enumerate()
    {
        let req = spot_order(
            OrderSide::Buy,
            OkxOrderType::Market,
            "600",
            None,
            tgt_ccy,
            "qo",
        )?;
        let leg = u32::try_from(idx + 1)?;
        assert_eq!(
            submit_single(&client, &ledger, &spot, &small_pol, &req, leg)?,
            policy_err("policy_notional_limit_exceeded")
        );
    }

    let swap = okx_scope(Product::Linear, Mode::Paper);
    let swap_pol = okx_policy(&swap, "500000", 1)?;
    let over_batch = [
        swap_market("4", Some("70000"), "bov1")?,
        swap_market("4", Some("70000"), "bov2")?,
    ];
    assert_eq!(
        submit_batch(&client, &ledger, &swap, &swap_pol, &over_batch, 3)?,
        policy_err("policy_notional_limit_exceeded")
    );

    let ok_batch = [
        swap_market("3", Some("70000"), "bok1")?,
        swap_market("3", Some("70000"), "bok2")?,
    ];
    let out = submit_batch(&client, &ledger, &swap, &swap_pol, &ok_batch, 4)??;
    assert!(matches!(
        out,
        OkxOrderSubmitOutcome::Dispatched {
            outcome: OkxOrderDispatchOutcome::Batch(ref items),
            ..
        } if items.len() == 2
    ));
    let seen = server.finish()?;
    assert_eq!(seen.len(), 1);
    let req = seen.first().ok_or("missing batch post")?;
    assert_eq!(req.path, "/api/v5/trade/batch-orders");
    let rows: Vec<Value> = serde_json::from_slice(&req.raw_body)?;
    assert_eq!(rows.len(), 2);
    for row in &rows {
        assert_wire_has_no_reference_px(row);
    }
    Ok(())
}
