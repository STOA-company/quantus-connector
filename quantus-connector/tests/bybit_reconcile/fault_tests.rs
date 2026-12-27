use qb_types::{Observed, Qty};
use quantus_connector::{
    BybitNewOrderRequest, BybitOrderSubmitOutcome, BybitReconcileTarget, BybitWriteGuard,
    ConnectorError, Mode, OrderSide, Product,
};
use rust_decimal::Decimal;

use crate::{
    ledger::{
        build_broker, build_order_client, deadline, fixed_clock, intent, order_approval, policy,
        runtime, scope, ReconcileLedger, TestResult,
    },
    server::{json_ok, MockBybitReconcileServer},
};

fn seed_accepted_order(
    origin: &str,
    ledger: &ReconcileLedger,
    sc: &quantus_connector::Scope,
    req: &BybitNewOrderRequest,
    leg_seq: u32,
) -> Result<(quantus_connector::IntentKey, String), Box<dyn std::error::Error>> {
    let client = build_order_client(origin)?;
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let key = intent(&sc.account_ref, &req.symbol, req.side, leg_seq);
    let pol = policy(sc, "100000", 1)?;
    let appr = order_approval(sc, &key, req, 1)?;
    let guard = BybitWriteGuard {
        policy: &pol,
        approval: &appr,
        intent_key: &key,
        scope: sc,
    };
    let out = rt.block_on(client.submit_order(&guard, req, ledger, &clock, deadline()?))?;
    let link_id = match out {
        BybitOrderSubmitOutcome::Dispatched {
            client_order_id, ..
        } => client_order_id,
        BybitOrderSubmitOutcome::AlreadyRecorded { record } => record.client_order_id,
    };
    Ok((key, link_id))
}

#[test]
fn reconcile_rejects_conflicting_duplicate_fill_conservation_drift_and_save_failure() -> TestResult
{
    let server = MockBybitReconcileServer::start(vec![json_ok(
        r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"ord-f-1"}}"#,
    )])?;
    let ledger = ReconcileLedger::new();
    let sc = scope(Product::Linear, Mode::Demo);
    let req = BybitNewOrderRequest::limit(
        "BTC/USDT:USDT",
        OrderSide::Buy,
        Decimal::from_str_exact("1.0")?,
        Decimal::from_str_exact("50000")?,
    );
    let (key, link_id) = seed_accepted_order(&server.origin, &ledger, &sc, &req, 1)?;
    let broker = build_broker(&server.origin)?;
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let target = BybitReconcileTarget::new(key.clone(), "BTC/USDT:USDT");

    // 1) Same execId with conflicting execQty -> Unknown.
    server.enqueue(vec![
        json_ok(format!(r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"orderId":"ord-f-1","orderLinkId":"{link_id}","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","orderStatus":"Filled","qty":"1.0","cumExecQty":"1.0","price":"50000"}}]}}}}"#)),
        json_ok(format!(r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"execId":"dup-1","orderId":"ord-f-1","orderLinkId":"{link_id}","symbol":"BTCUSDT","execQty":"0.4","execPrice":"50000","execTime":"1700000001000"}},{{"execId":"dup-1","orderId":"ord-f-1","orderLinkId":"{link_id}","symbol":"BTCUSDT","execQty":"0.6","execPrice":"50000","execTime":"1700000001000"}}],"nextPageCursor":""}}}}"#)),
    ])?;
    let dup_conflict =
        rt.block_on(broker.bybit_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        dup_conflict,
        Observed::Unknown { ref reason } if reason == "bybit_reconcile_conflicting_duplicate_fill"
    ));

    // 2) sum(fills) != cumExecQty -> Unknown.
    server.enqueue(vec![
        json_ok(format!(r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"orderId":"ord-f-1","orderLinkId":"{link_id}","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","orderStatus":"Filled","qty":"1.0","cumExecQty":"1.0","price":"50000"}}]}}}}"#)),
        json_ok(format!(r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"execId":"e-short","orderId":"ord-f-1","orderLinkId":"{link_id}","symbol":"BTCUSDT","execQty":"0.9","execPrice":"50000","execTime":"1700000001000"}}],"nextPageCursor":""}}}}"#)),
    ])?;
    let mismatch =
        rt.block_on(broker.bybit_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        mismatch,
        Observed::Unknown { ref reason } if reason == "bybit_reconcile_fills_mismatch_cum_exec_qty"
    ));

    // 3) Valid Filled order, but ledger.save_reconcile fails -> Unknown and ledger stays unmodified.
    server.enqueue(vec![
        json_ok(format!(r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"orderId":"ord-f-1","orderLinkId":"{link_id}","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","orderStatus":"Filled","qty":"1.0","cumExecQty":"1.0","price":"50000"}}]}}}}"#)),
        json_ok(format!(r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"execId":"e-full","orderId":"ord-f-1","orderLinkId":"{link_id}","symbol":"BTCUSDT","execQty":"1.0","execPrice":"50000","execTime":"1700000001000"}}],"nextPageCursor":""}}}}"#)),
    ])?;
    ledger.inject_next_save_reconcile_failure("save_io_err");
    let save_err =
        rt.block_on(broker.bybit_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        save_err,
        Observed::Unknown { ref reason } if reason.contains("save_io_err")
    ));
    assert!(ledger.snapshot(&key).and_then(|r| r.reconciled).is_none());

    let _reqs = server.finish()?;
    Ok(())
}

#[test]
fn reconcile_keeps_spot_quote_coin_market_buy_unknown_and_blocks_live_mode() -> TestResult {
    let server = MockBybitReconcileServer::start(vec![json_ok(
        r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"ord-q-1"}}"#,
    )])?;
    let ledger = ReconcileLedger::new();
    let sc = scope(Product::Spot, Mode::Demo);
    let req =
        BybitNewOrderRequest::market("BTC/USDT", OrderSide::Buy, Decimal::from_str_exact("500")?);
    let (key, link_id) = seed_accepted_order(&server.origin, &ledger, &sc, &req, 2)?;
    let broker = build_broker(&server.origin)?;
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let target = BybitReconcileTarget::new(key.clone(), "BTC/USDT");

    // Live mode blocked with 0 HTTP calls.
    let live_res = rt.block_on(broker.bybit_reconcile_order(
        &scope(Product::Spot, Mode::Live),
        &target,
        &ledger,
        &clock,
        deadline()?,
    ));
    assert!(matches!(
        live_res,
        Err(ConnectorError::Unsupported { ref reason }) if reason == "bybit_live_mode_forbidden"
    ));

    // Spot quoteCoin market buy cannot prove exact base-qty conservation -> Observed::Unknown.
    server.enqueue(vec![
        json_ok(format!(r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"orderId":"ord-q-1","orderLinkId":"{link_id}","symbol":"BTCUSDT","side":"Buy","orderType":"Market","marketUnit":"quoteCoin","orderStatus":"Filled","qty":"500","cumExecQty":"0.01","cumExecValue":"500"}}]}}}}"#)),
        json_ok(format!(r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"execId":"eq-1","orderId":"ord-q-1","orderLinkId":"{link_id}","symbol":"BTCUSDT","execQty":"0.01","execPrice":"50000","execTime":"1700000001000"}}],"nextPageCursor":""}}}}"#)),
    ])?;
    let quote_unknown =
        rt.block_on(broker.bybit_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        quote_unknown,
        Observed::Unknown { ref reason } if reason == "bybit_reconcile_quote_coin_unit_ambiguous"
    ));

    // Account mismatch returns Unknown without touching ledger.
    let mut other_sc = sc.clone();
    other_sc.account_ref = "other-acct".to_owned();
    let acct_mismatch = rt.block_on(broker.bybit_reconcile_order(
        &other_sc,
        &target,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        acct_mismatch,
        Observed::Unknown { ref reason } if reason == "bybit_reconcile_account_mismatch"
    ));

    assert_eq!(
        ledger.snapshot(&key).map(|r| r.requested_qty),
        Some(Qty::parse("500")?)
    );
    let _reqs = server.finish()?;
    Ok(())
}

#[test]
fn reconcile_rejects_link_id_mismatch_over_qty_and_cursor_cycle() -> TestResult {
    let server = MockBybitReconcileServer::start(vec![json_ok(
        r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"ord-m-1"}}"#,
    )])?;
    let ledger = ReconcileLedger::new();
    let sc = scope(Product::Linear, Mode::Demo);
    let req = BybitNewOrderRequest::limit(
        "BTC/USDT:USDT",
        OrderSide::Buy,
        Decimal::from_str_exact("1.0")?,
        Decimal::from_str_exact("50000")?,
    );
    let (key, link_id) = seed_accepted_order(&server.origin, &ledger, &sc, &req, 3)?;
    let broker = build_broker(&server.origin)?;
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let target = BybitReconcileTarget::new(key.clone(), "BTC/USDT:USDT").with_order_id("ord-m-1");

    // 1) Response orderLinkId differs from ledger client_order_id -> Unknown.
    server.enqueue(vec![
        json_ok(r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"ord-m-1","orderLinkId":"other-link","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","orderStatus":"Filled","qty":"1.0","cumExecQty":"1.0","price":"50000"}]}}"#),
        json_ok(r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"execId":"e1","orderId":"ord-m-1","symbol":"BTCUSDT","execQty":"1.0","execPrice":"50000","execTime":"1700000001000"}],"nextPageCursor":""}}"#),
    ])?;
    let link_bad =
        rt.block_on(broker.bybit_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        link_bad,
        Observed::Unknown { ref reason } if reason == "bybit_reconcile_order_link_id_mismatch"
    ));

    // 2) Exchange qty > ledger requested_qty -> Unknown before fetching fills.
    server.enqueue(vec![json_ok(format!(
        r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"orderId":"ord-m-1","orderLinkId":"{link_id}","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","orderStatus":"New","qty":"2.0","cumExecQty":"0","price":"50000"}}]}}}}"#
    ))])?;
    let over_qty =
        rt.block_on(broker.bybit_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        over_qty,
        Observed::Unknown { ref reason } if reason == "bybit_reconcile_accepted_qty_exceeds_intent"
    ));

    // 3) Execution list cursor cycle -> Unknown.
    server.enqueue(vec![
        json_ok(format!(
            r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"orderId":"ord-m-1","orderLinkId":"{link_id}","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","orderStatus":"PartiallyFilled","qty":"1.0","cumExecQty":"0.5","price":"50000"}}]}}}}"#
        )),
        json_ok(r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":"cyc"}}"#),
        json_ok(r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":"cyc"}}"#),
    ])?;
    let cycle =
        rt.block_on(broker.bybit_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        cycle,
        Observed::Unknown { ref reason } if reason == "page_cursor_cycle"
    ));
    let _reqs = server.finish()?;
    Ok(())
}

#[test]
fn reconcile_rejects_side_mismatch_and_non_usdt_linear_symbol() -> TestResult {
    let server = MockBybitReconcileServer::start(vec![json_ok(
        r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"ord-side-1"}}"#,
    )])?;
    let ledger = ReconcileLedger::new();
    let sc = scope(Product::Linear, Mode::Demo);
    let req = BybitNewOrderRequest::limit(
        "BTC/USDT:USDT",
        OrderSide::Buy,
        Decimal::from_str_exact("1.0")?,
        Decimal::from_str_exact("50000")?,
    );
    let (key, link_id) = seed_accepted_order(&server.origin, &ledger, &sc, &req, 40)?;
    let broker = build_broker(&server.origin)?;
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let target =
        BybitReconcileTarget::new(key.clone(), "BTC/USDT:USDT").with_order_id("ord-side-1");

    // Exchange responds with opposite side ("Sell") while ledger intent is Buy -> Unknown, 0 fills GET.
    server.enqueue(vec![json_ok(format!(
        r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"orderId":"ord-side-1","orderLinkId":"{link_id}","symbol":"BTCUSDT","side":"Sell","orderType":"Limit","orderStatus":"Filled","qty":"1.0","cumExecQty":"1.0","price":"50000"}}]}}}}"#
    ))])?;
    let side_bad =
        rt.block_on(broker.bybit_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?;
    assert_eq!(
        side_bad,
        Observed::Unknown {
            reason: "bybit_reconcile_side_mismatch".to_owned()
        }
    );
    assert!(ledger.snapshot(&key).and_then(|r| r.reconciled).is_none());

    // Non-USDT Linear reconcile target rejected before any network call.
    let usdc_key = intent(&sc.account_ref, "BTC/USDC:USDC", OrderSide::Buy, 41);
    let usdc_target = BybitReconcileTarget::new(usdc_key, "BTC/USDC:USDC");
    assert_eq!(
        rt.block_on(broker.bybit_reconcile_order(&sc, &usdc_target, &ledger, &clock, deadline()?))
            .err(),
        Some(ConnectorError::Unsupported {
            reason: "bybit_linear_usdt_only".to_owned()
        })
    );
    // Only 2 HTTP calls total: initial order POST + 1 order realtime GET (0 fills GETs).
    assert_eq!(server.finish()?.len(), 2);
    Ok(())
}
