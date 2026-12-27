use quantus_connector::{
    BinanceNewOrderRequest, BinanceOrderDispatchOutcome, BinanceOrderError, BinanceOrderSize,
    BinanceOrderSubmitOutcome, BinancePositionSide, BinanceWriteGuard, Mode, OrderSide, Product,
    TimeInForce,
};
use rust_decimal::Decimal;

use crate::{
    ledger::{
        build_client, deadline, fixed_clock, intent, order_approval, policy, runtime, scope,
        TestLedger, TestResult,
    },
    server::{json_ok, MockBinanceOrderServer},
};

#[test]
fn binance_spot_market_quote_budget_sends_only_quote_order_qty() -> TestResult {
    let clk = fixed_clock()?;
    let srv = MockBinanceOrderServer::start(vec![json_ok(
        r#"{"symbol":"BTCUSDT","orderId":5001,"clientOrderId":"cid-quote-1","status":"FILLED"}"#,
    )])?;
    let client = build_client(Some(&srv.origin), None, false)?;
    let ledger = TestLedger::new();
    let rt = runtime()?;
    let sc = scope(Product::Spot, Mode::Paper);
    let pol = policy(&sc, "1000", 1)?;
    let key = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, 1);
    let req = BinanceNewOrderRequest::spot_market_quote_buy(
        "BTC/USDT",
        Decimal::from_str_exact("100.50")?,
    )
    .with_client_order_id("cid-quote-1");
    let app = order_approval(&sc, &key, &req, 1)?;
    let guard = BinanceWriteGuard {
        policy: &pol,
        approval: &app,
        intent_key: &key,
        scope: &sc,
    };
    let res = rt.block_on(client.submit_order(&guard, &req, &ledger, &clk, deadline()?))?;
    assert!(matches!(
        res,
        BinanceOrderSubmitOutcome::Dispatched {
            outcome: BinanceOrderDispatchOutcome::Accepted { ref order_id, .. },
            ..
        } if order_id == "5001"
    ));

    let reqs = srv.finish()?;
    let r1 = reqs.first().ok_or("missing req 1")?;
    assert_eq!(r1.method, "POST");
    assert_eq!(r1.path, "/api/v3/order");
    assert_eq!(r1.param("quoteOrderQty"), Some("100.5"));
    assert_eq!(r1.param("quantity"), None);
    assert!(r1.api_key_valid && r1.sig_valid);
    Ok(())
}

#[test]
fn binance_spot_market_base_requires_reference_price_and_omits_it_from_wire() -> TestResult {
    let clk = fixed_clock()?;
    let srv = MockBinanceOrderServer::start(vec![json_ok(
        r#"{"symbol":"BTCUSDT","orderId":5002,"clientOrderId":"cid-base-1","status":"FILLED"}"#,
    )])?;
    let client = build_client(Some(&srv.origin), None, false)?;
    let ledger = TestLedger::new();
    let rt = runtime()?;
    let sc = scope(Product::Spot, Mode::Paper);
    let pol = policy(&sc, "1000", 1)?;
    let key = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, 2);

    let mut no_ref = BinanceNewOrderRequest::spot_market_base(
        "BTC/USDT",
        OrderSide::Buy,
        Decimal::from_str_exact("0.003")?,
        Decimal::from_str_exact("90000")?,
    )
    .with_client_order_id("cid-base-1");
    no_ref.market_reference_price = None;
    let bad_app = order_approval(&sc, &key, &no_ref, 1)?;
    let bad_guard = BinanceWriteGuard {
        policy: &pol,
        approval: &bad_app,
        intent_key: &key,
        scope: &sc,
    };
    assert!(matches!(
        rt.block_on(client.submit_order(&bad_guard, &no_ref, &ledger, &clk, deadline()?)),
        Err(BinanceOrderError::PolicyRejected { .. })
    ));
    assert_eq!(ledger.claim_calls(), 0);

    let req = BinanceNewOrderRequest::spot_market_base(
        "BTC/USDT",
        OrderSide::Buy,
        Decimal::from_str_exact("0.003")?,
        Decimal::from_str_exact("90000")?,
    )
    .with_client_order_id("cid-base-1");
    let app = order_approval(&sc, &key, &req, 1)?;
    let guard = BinanceWriteGuard {
        policy: &pol,
        approval: &app,
        intent_key: &key,
        scope: &sc,
    };
    let out = rt.block_on(client.submit_order(&guard, &req, &ledger, &clk, deadline()?))?;
    assert!(matches!(
        out,
        BinanceOrderSubmitOutcome::Dispatched {
            outcome: BinanceOrderDispatchOutcome::Accepted { ref order_id, .. },
            ..
        } if order_id == "5002"
    ));

    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 1);
    let r = reqs.first().ok_or("missing req")?;
    assert_eq!(r.param("quantity"), Some("0.003"));
    assert_eq!(r.param("quoteOrderQty"), None);
    assert_eq!(r.param("market_reference_price"), None);
    assert_eq!(r.param("marketReferencePrice"), None);
    Ok(())
}

#[test]
fn binance_linear_rejects_bad_client_id_and_wrong_unit_with_zero_claims() -> TestResult {
    let clk = fixed_clock()?;
    let srv = MockBinanceOrderServer::start(Vec::new())?;
    let client = build_client(None, Some(&srv.origin), false)?;
    let ledger = TestLedger::new();
    let rt = runtime()?;
    let sc = scope(Product::Linear, Mode::Demo);
    let pol = policy(&sc, "100000", 1)?;
    let key = intent(&sc.account_ref, "BTC/USDT:USDT", OrderSide::Sell, 1);

    let valid_ref = BinanceNewOrderRequest::linear_limit(
        "BTC/USDT:USDT",
        OrderSide::Sell,
        Decimal::from_str_exact("0.5")?,
        Decimal::from_str_exact("95000")?,
    );
    let bad_id_req = valid_ref
        .clone()
        .with_client_order_id("1234567890123456789012345678901234567");
    let ref_app = order_approval(&sc, &key, &valid_ref, 1)?;
    let bad_guard = BinanceWriteGuard {
        policy: &pol,
        approval: &ref_app,
        intent_key: &key,
        scope: &sc,
    };
    assert!(matches!(
        rt.block_on(client.submit_order(&bad_guard, &bad_id_req, &ledger, &clk, deadline()?)),
        Err(BinanceOrderError::PreSendRejected { .. })
    ));

    let mut wrong_unit = valid_ref;
    wrong_unit.size = BinanceOrderSize::QuoteBudget(Decimal::from_str_exact("100")?);
    let wrong_app = order_approval(&sc, &key, &wrong_unit, 1)?;
    let wrong_guard = BinanceWriteGuard {
        policy: &pol,
        approval: &wrong_app,
        intent_key: &key,
        scope: &sc,
    };
    assert!(matches!(
        rt.block_on(client.submit_order(&wrong_guard, &wrong_unit, &ledger, &clk, deadline()?)),
        Err(BinanceOrderError::PreSendRejected { .. })
    ));
    assert_eq!(ledger.claim_calls(), 0);
    assert!(srv.finish()?.is_empty());
    Ok(())
}

#[test]
fn binance_linear_contracts_reduce_only_position_side_and_36char_client_id() -> TestResult {
    let clk = fixed_clock()?;
    let cid_36 = "Lin_Order-36chars_0123456789ABCDEFGH";
    assert_eq!(cid_36.len(), 36);
    let srv = MockBinanceOrderServer::start(vec![json_ok(format!(
        r#"{{"symbol":"BTCUSDT","orderId":9001,"clientOrderId":"{cid_36}","status":"NEW"}}"#
    ))])?;
    let client = build_client(None, Some(&srv.origin), false)?;
    let ledger = TestLedger::new();
    let rt = runtime()?;
    let sc = scope(Product::Linear, Mode::Demo);
    let pol = policy(&sc, "100000", 1)?;
    let key = intent(&sc.account_ref, "BTC/USDT:USDT", OrderSide::Sell, 1);

    let req = BinanceNewOrderRequest::linear_limit(
        "BTC/USDT:USDT",
        OrderSide::Sell,
        Decimal::from_str_exact("0.5")?,
        Decimal::from_str_exact("95000")?,
    )
    .with_time_in_force(TimeInForce::Ioc)
    .with_reduce_only(true)
    .with_position_side(BinancePositionSide::Both)
    .with_client_order_id(cid_36);
    let app = order_approval(&sc, &key, &req, 1)?;
    let guard = BinanceWriteGuard {
        policy: &pol,
        approval: &app,
        intent_key: &key,
        scope: &sc,
    };
    let out = rt.block_on(client.submit_order(&guard, &req, &ledger, &clk, deadline()?))?;
    assert!(matches!(
        out,
        BinanceOrderSubmitOutcome::Dispatched {
            outcome: BinanceOrderDispatchOutcome::Accepted { ref order_id, .. },
            ..
        } if order_id == "9001"
    ));

    let reqs = srv.finish()?;
    let r = reqs.first().ok_or("missing linear req")?;
    assert_eq!(r.path, "/fapi/v1/order");
    assert_eq!(r.param("quantity"), Some("0.5"));
    assert_eq!(r.param("price"), Some("95000"));
    assert_eq!(r.param("timeInForce"), Some("IOC"));
    assert_eq!(r.param("reduceOnly"), Some("true"));
    assert_eq!(r.param("positionSide"), Some("BOTH"));
    assert_eq!(r.param("newClientOrderId"), Some(cid_36));
    assert!(r.api_key_valid && r.sig_valid);
    Ok(())
}

#[test]
fn binance_duplicate_intent_sends_single_http_and_conflict_rejected_without_http() -> TestResult {
    let clk = fixed_clock()?;
    let srv = MockBinanceOrderServer::start(vec![json_ok(
        r#"{"symbol":"BTCUSDT","orderId":7001,"clientOrderId":"cid-dup-1","status":"NEW"}"#,
    )])?;
    let client = build_client(Some(&srv.origin), None, false)?;
    let ledger = TestLedger::new();
    let rt = runtime()?;
    let sc = scope(Product::Spot, Mode::Paper);
    let pol = policy(&sc, "100000", 1)?;
    let key = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, 10);
    let req = BinanceNewOrderRequest::spot_limit(
        "BTC/USDT",
        OrderSide::Buy,
        Decimal::from_str_exact("0.1")?,
        Decimal::from_str_exact("90000")?,
    )
    .with_client_order_id("cid-dup-1");
    let app = order_approval(&sc, &key, &req, 1)?;
    let guard = BinanceWriteGuard {
        policy: &pol,
        approval: &app,
        intent_key: &key,
        scope: &sc,
    };

    let first = rt.block_on(client.submit_order(&guard, &req, &ledger, &clk, deadline()?))?;
    assert!(matches!(
        first,
        BinanceOrderSubmitOutcome::Dispatched { .. }
    ));
    let replay = rt.block_on(client.submit_order(&guard, &req, &ledger, &clk, deadline()?))?;
    assert!(matches!(
        replay,
        BinanceOrderSubmitOutcome::AlreadyRecorded { .. }
    ));

    let mutated = BinanceNewOrderRequest::spot_limit(
        "BTC/USDT",
        OrderSide::Buy,
        Decimal::from_str_exact("0.2")?,
        Decimal::from_str_exact("90000")?,
    )
    .with_client_order_id("cid-dup-1");
    let mut_app = order_approval(&sc, &key, &mutated, 1)?;
    let mut_guard = BinanceWriteGuard {
        policy: &pol,
        approval: &mut_app,
        intent_key: &key,
        scope: &sc,
    };
    let conflict =
        rt.block_on(client.submit_order(&mut_guard, &mutated, &ledger, &clk, deadline()?));
    assert!(matches!(conflict, Err(BinanceOrderError::Conflict(_))));
    assert_eq!(srv.finish()?.len(), 1);
    Ok(())
}
