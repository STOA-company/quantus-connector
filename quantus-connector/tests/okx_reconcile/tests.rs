use qb_types::{Observed, Qty, Secret};
use quantus_connector::{
    Broker, BrokerConfig, LedgerState, Market, Mode, OkxApiKeyCredentials, OkxAuthProfile,
    OkxBrokerCode, OkxConfig, OkxNewOrderRequest, OkxOAuthCredentials, OkxOrderClient,
    OkxOrderDispatchOutcome, OkxOrderMarketSpec, OkxOrderSubmitOutcome, OkxOrderType, OkxPosSide,
    OkxReconcileTarget, OkxSwapMarginMode, OkxWriteGuard, OrderSide, Product, ReadOnly,
    ReconcileStatus, Scope, Venue,
};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    ledger::{
        deadline, fixed_clock, okx_intent, okx_order_approval, okx_policy, runtime,
        ReconcileLedger, TestResult,
    },
    server::{
        json_ok, CapturedReq, MockOkxReconcileServer, MockReply, TEST_BROKER_CODE, TEST_KEY,
        TEST_OAUTH_TOKEN, TEST_PASS, TEST_SECRET,
    },
};

pub fn dec(raw: &str) -> Result<Decimal, Box<dyn std::error::Error>> {
    Ok(Decimal::from_str_exact(raw)?)
}

pub fn api_auth() -> OkxAuthProfile {
    OkxAuthProfile::ApiKey(OkxApiKeyCredentials::new(
        Secret::new(TEST_KEY.to_owned()),
        Secret::new(TEST_SECRET.to_owned()),
        Secret::new(TEST_PASS.to_owned()),
    ))
}

pub fn oauth_auth() -> OkxAuthProfile {
    OkxAuthProfile::OAuth(OkxOAuthCredentials::new(Secret::new(
        TEST_OAUTH_TOKEN.to_owned(),
    )))
}

pub fn swap_scope(account: &str, mode: Mode) -> Scope {
    Scope {
        venue: Venue::Okx,
        account_ref: account.to_owned(),
        market: Market::Crypto,
        product: Product::Linear,
        mode,
        request_id: "req-okx-rec".to_owned(),
    }
}

pub fn swap_limit_req(
    inst_id: &str,
    sz: &str,
    px: &str,
    cl_ord_id: Option<&str>,
) -> Result<OkxNewOrderRequest, Box<dyn std::error::Error>> {
    Ok(OkxNewOrderRequest {
        inst_id: inst_id.to_owned(),
        market_spec: OkxOrderMarketSpec::Swap {
            margin_mode: OkxSwapMarginMode::Cross,
            reduce_only: false,
            pos_side: Some(OkxPosSide::Net),
        },
        side: OrderSide::Buy,
        order_type: OkxOrderType::Limit,
        sz: dec(sz)?,
        px: Some(dec(px)?),
        market_reference_px: None,
        cl_ord_id: cl_ord_id.map(str::to_owned),
        attach_algo_ords: Vec::new(),
        caller_tag_override: None,
        rwa_spec: None,
    })
}

pub fn order_json(
    ord_id: &str,
    cl_ord_id: &str,
    inst_id: &str,
    state: &str,
    sz: &str,
    acc_fill_sz: &str,
    avg_px: &str,
) -> String {
    format!(
        r#"{{"code":"0","msg":"","data":[{{"ordId":"{ord_id}","clOrdId":"{cl_ord_id}","instId":"{inst_id}","state":"{state}","sz":"{sz}","accFillSz":"{acc_fill_sz}","avgPx":"{avg_px}"}}]}}"#
    )
}

pub fn fill_item(
    inst_id: &str,
    ord_id: &str,
    cl_ord_id: &str,
    trade_id: &str,
    bill_id: &str,
    fill_sz: &str,
    fill_px: &str,
) -> String {
    format!(
        r#"{{"instId":"{inst_id}","ordId":"{ord_id}","clOrdId":"{cl_ord_id}","tradeId":"{trade_id}","billId":"{bill_id}","fillSz":"{fill_sz}","fillPx":"{fill_px}","ts":"1763769601000"}}"#
    )
}

fn submit_auto_swap_and_drop(
    rt: &tokio::runtime::Runtime,
    origin: &str,
    ledger: &ReconcileLedger,
    scope: &Scope,
    key: &quantus_connector::IntentKey,
) -> Result<String, Box<dyn std::error::Error>> {
    let cfg = OkxConfig::new(origin, api_auth())
        .with_broker_code(OkxBrokerCode::parse(TEST_BROKER_CODE)?);
    let client = OkxOrderClient::new(cfg)?;
    let clock = fixed_clock()?;
    let policy = okx_policy(scope, "1000000", 1)?;
    let req = swap_limit_req("BTC-USDT-SWAP", "10", "50000", None)?;
    let expected_cl_id = key.client_order_id();
    let app = okx_order_approval(scope, key, &req, 1)?;
    let guard = OkxWriteGuard {
        policy: &policy,
        approval: &app,
        intent_key: key,
        scope,
    };
    let first =
        rt.block_on(client.submit_order(&guard, &req, None, ledger, &clock, deadline()?))?;
    assert!(matches!(
        first,
        OkxOrderSubmitOutcome::Dispatched {
            attempt_id: 1,
            ref client_order_id,
            outcome: OkxOrderDispatchOutcome::Unknown { ref reason },
            record: Some(ref rec),
        } if client_order_id == &expected_cl_id
            && reason == "http_transport_error"
            && matches!(rec.state, LedgerState::Unknown { .. })
    ));
    let retry =
        rt.block_on(client.submit_order(&guard, &req, None, ledger, &clock, deadline()?))?;
    assert!(matches!(
        retry,
        OkxOrderSubmitOutcome::AlreadyRecorded { ref record }
            if record.client_order_id == expected_cl_id
    ));
    Ok(expected_cl_id)
}

fn assert_e2e_wire_trace(seen: &[CapturedReq], cl_id: &str) -> TestResult {
    let posts: Vec<_> = seen.iter().filter(|r| r.method == "POST").collect();
    assert_eq!(posts.len(), 1);
    let post = posts.first().ok_or("missing post")?;
    assert!(post.api_sig_valid);
    let post_json: Value = serde_json::from_slice(&post.raw_body)?;
    assert_eq!(
        post_json.get("clOrdId").and_then(Value::as_str),
        Some(cl_id)
    );
    let gets: Vec<_> = seen.iter().filter(|r| r.method == "GET").collect();
    assert_eq!(gets.len(), 7);
    assert!(gets
        .iter()
        .all(|r| r.api_sig_valid && r.header("x-simulated-trading") == Some("1")));
    let expected_order_q = format!("/api/v5/trade/order?instId=BTC-USDT-SWAP&clOrdId={cl_id}");
    assert_eq!(
        gets.first().map(|r| r.target.as_str()),
        Some(expected_order_q.as_str())
    );
    assert_eq!(
        gets.get(2).map(|r| r.target.as_str()),
        Some("/api/v5/trade/fills?instId=BTC-USDT-SWAP&ordId=90001&after=b-200")
    );
    Ok(())
}

fn enqueue_e2e_reconcile_replies(server: &MockOkxReconcileServer, cl_id: &str) -> TestResult {
    let f2 = fill_item(
        "BTC-USDT-SWAP",
        "90001",
        cl_id,
        "t-200",
        "b-200",
        "2.5",
        "50000",
    );
    let f1 = fill_item(
        "BTC-USDT-SWAP",
        "90001",
        cl_id,
        "t-100",
        "b-100",
        "1.5",
        "49990",
    );
    let f3 = fill_item(
        "BTC-USDT-SWAP",
        "90001",
        cl_id,
        "t-300",
        "b-300",
        "2.5",
        "50010",
    );
    server.enqueue(vec![
        json_ok(order_json(
            "90001",
            cl_id,
            "BTC-USDT-SWAP",
            "partially_filled",
            "10",
            "4",
            "49996.25",
        )),
        json_ok(format!(r#"{{"code":"0","msg":"","data":[{f2}]}}"#)),
        json_ok(format!(r#"{{"code":"0","msg":"","data":[{f2},{f1}]}}"#)),
        json_ok(r#"{"code":"0","msg":"","data":[]}"#),
        json_ok(order_json(
            "90001",
            cl_id,
            "BTC-USDT-SWAP",
            "canceled",
            "10",
            "6.5",
            "50001.5",
        )),
        json_ok(format!(r#"{{"code":"0","msg":"","data":[{f3},{f1}]}}"#)),
        json_ok(r#"{"code":"0","msg":"","data":[]}"#),
    ])
}

#[test]
fn e2e_auto_cl_ord_id_tcp_drop_retry_and_multipage_reconcile_conservation() -> TestResult {
    let server = MockOkxReconcileServer::start(vec![MockReply::DropTcp])?;
    let broker: Broker<ReadOnly> = Broker::read_only(
        BrokerConfig::new().with_okx(OkxConfig::new(&server.origin, api_auth())),
    )?;
    let ledger = ReconcileLedger::new();
    let clock = fixed_clock()?;
    let rt = runtime()?;
    let scope = swap_scope("acct-okx-rec-01", Mode::Paper);
    let key = okx_intent(&scope.account_ref, "BTC-USDT-SWAP", OrderSide::Buy, 1);
    let cl_id = submit_auto_swap_and_drop(&rt, &server.origin, &ledger, &scope, &key)?;
    assert_eq!(cl_id.len(), 32);
    enqueue_e2e_reconcile_replies(&server, &cl_id)?;

    let target = OkxReconcileTarget::new(key.clone(), "BTC-USDT-SWAP");
    let Observed::Known(snap1) =
        rt.block_on(broker.okx_reconcile_order(&scope, &target, &ledger, &clock, deadline()?))?
    else {
        return Err("expected Known pass1".into());
    };
    assert_eq!(snap1.cumulative_filled, Qty::parse("4")?);
    assert_eq!(snap1.open_remaining, Qty::parse("6")?);
    assert_eq!(snap1.fills.len(), 2);
    assert_eq!(snap1.status, ReconcileStatus::Open);

    let Observed::Known(snap2) =
        rt.block_on(broker.okx_reconcile_order(&scope, &target, &ledger, &clock, deadline()?))?
    else {
        return Err("expected Known pass2".into());
    };
    assert_eq!(snap2.cumulative_filled, Qty::parse("6.5")?);
    assert_eq!(snap2.confirmed_cancelled, Qty::parse("3.5")?);
    assert_eq!(snap2.open_remaining, Qty::parse("0")?);
    assert_eq!(snap2.fills.len(), 3);
    assert_eq!(snap2.status, ReconcileStatus::Closed);
    assert_eq!(
        ledger.snapshot(&key).and_then(|r| r.reconciled),
        Some(snap2)
    );

    assert_e2e_wire_trace(&server.finish()?, &cl_id)
}

#[test]
fn okx_open_orders_pagination_cursor_cycle_max_pages_and_oauth_paper_sim_header() -> TestResult {
    let p1 = r#"{"code":"0","msg":"","data":[{"ordId":"300","clOrdId":"c3","instId":"BTC-USDT-SWAP","state":"live","sz":"2","accFillSz":"0","avgPx":""},{"ordId":"200","clOrdId":"c2","instId":"BTC-USDT-SWAP","state":"partially_filled","sz":"4","accFillSz":"1","avgPx":"50000"}]}"#;
    let p2 = r#"{"code":"0","msg":"","data":[{"ordId":"100","clOrdId":"c1","instId":"BTC-USDT-SWAP","state":"live","sz":"1","accFillSz":"0","avgPx":""}]}"#;
    let empty = r#"{"code":"0","msg":"","data":[]}"#;
    let server = MockOkxReconcileServer::start(vec![
        json_ok(p1),
        json_ok(p2),
        json_ok(empty),
        json_ok(p1),
        json_ok(p1),
        json_ok(p1),
        json_ok(p2),
    ])?;
    let oauth_broker: Broker<ReadOnly> = Broker::read_only(
        BrokerConfig::new().with_okx(OkxConfig::new(&server.origin, oauth_auth())),
    )?;
    let capped_broker: Broker<ReadOnly> = Broker::read_only(
        BrokerConfig::new()
            .with_okx(OkxConfig::new(&server.origin, oauth_auth()).with_max_pages(2)),
    )?;
    let clock = fixed_clock()?;
    let rt = runtime()?;
    let paper_scope = swap_scope("acct-oauth-paper", Mode::Paper);

    let Observed::Known(rows) = rt.block_on(oauth_broker.okx_open_orders(
        &paper_scope,
        Some("BTC-USDT-SWAP"),
        &clock,
        deadline()?,
    ))?
    else {
        return Err("expected Known open orders".into());
    };
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rt.block_on(oauth_broker.okx_open_orders(
            &paper_scope,
            Some("BTC-USDT-SWAP"),
            &clock,
            deadline()?,
        ))?,
        Observed::Unknown {
            reason: "page_cursor_cycle".to_owned()
        }
    );
    assert_eq!(
        rt.block_on(capped_broker.okx_open_orders(
            &paper_scope,
            Some("BTC-USDT-SWAP"),
            &clock,
            deadline()?,
        ))?,
        Observed::Unknown {
            reason: "page_limit_exceeded".to_owned()
        }
    );

    let seen = server.finish()?;
    assert_eq!(seen.len(), 7);
    let expected_bearer = format!("Bearer {TEST_OAUTH_TOKEN}");
    for req in &seen {
        assert_eq!(req.header("authorization"), Some(expected_bearer.as_str()));
        assert_eq!(req.header("x-simulated-trading"), Some("1"));
        assert_eq!(req.header("ok-access-key"), None);
    }
    assert_eq!(
        seen.get(1).map(|r| r.target.as_str()),
        Some("/api/v5/trade/orders-pending?instId=BTC-USDT-SWAP&after=200")
    );
    Ok(())
}
