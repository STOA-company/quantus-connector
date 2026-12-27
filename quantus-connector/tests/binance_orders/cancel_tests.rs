use quantus_connector::{
    BinanceCancelOrderRequest, BinanceCancelOutcome, BinanceCancelSubmitOutcome, BinanceOrderError,
    BinanceWriteGuard, LedgerState, Mode, OrderSide, Product,
};

use crate::{
    algo_and_cancel_tests::seed_accepted,
    ledger::{
        build_client, cancel_approval, deadline, fixed_clock, intent, policy, runtime, scope,
        TestLedger, TestResult,
    },
    server::{json_ok, MockBinanceOrderServer},
};

#[test]
fn binance_single_cancel_verifies_ledger_blocks_closed_and_records_unknown() -> TestResult {
    let clk = fixed_clock()?;
    let srv = MockBinanceOrderServer::start(vec![json_ok(
        r#"{"symbol":"BTCUSDT","orderId":6100,"origClientOrderId":"spot-ord-1","status":"CANCELED"}"#,
    )])?;
    let client = build_client(Some(&srv.origin), None, false)?;
    let ledger = TestLedger::new();
    let rt = runtime()?;
    let sc = scope(Product::Spot, Mode::Paper);
    let pol = policy(&sc, "100000", 1)?;

    let orig_key = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, 1);
    seed_accepted(&ledger, &orig_key, "spot-ord-1", "6100", "0.1", false)?;

    // Wrong order_id blocked before claim & HTTP
    let cncl_key = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, 2);
    let wrong_req = BinanceCancelOrderRequest::new(orig_key.clone(), "BTC/USDT", "9999");
    let wrong_app = cancel_approval(&sc, &cncl_key, &wrong_req, 1)?;
    let wrong_guard = BinanceWriteGuard {
        policy: &pol,
        approval: &wrong_app,
        intent_key: &cncl_key,
        scope: &sc,
    };
    assert!(matches!(
        rt.block_on(client.cancel_order(&wrong_guard, &wrong_req, &ledger, &clk, deadline()?)),
        Err(BinanceOrderError::PreSendRejected { ref reason }) if reason == "binance_cancel_order_id_mismatch"
    ));

    // Valid cancel -> CancelPendingReconcile + LedgerState::Unknown
    let good_req = BinanceCancelOrderRequest::new(orig_key.clone(), "BTC/USDT", "6100")
        .with_orig_client_order_id("spot-ord-1");
    let good_app = cancel_approval(&sc, &cncl_key, &good_req, 1)?;
    let good_guard = BinanceWriteGuard {
        policy: &pol,
        approval: &good_app,
        intent_key: &cncl_key,
        scope: &sc,
    };
    let out =
        rt.block_on(client.cancel_order(&good_guard, &good_req, &ledger, &clk, deadline()?))?;
    assert!(matches!(
        out,
        BinanceCancelSubmitOutcome::Dispatched {
            outcome: BinanceCancelOutcome::CancelPendingReconcile { ref order_id, .. },
            ..
        } if order_id == "6100"
    ));
    assert!(matches!(
        ledger.snapshot(&cncl_key).map(|r| r.state),
        Some(LedgerState::Unknown { .. })
    ));

    // Closed original order blocked with 0 HTTP
    let closed_key = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, 5);
    seed_accepted(&ledger, &closed_key, "spot-ord-2", "6200", "0.1", true)?;
    let cncl2_key = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, 6);
    let closed_req = BinanceCancelOrderRequest::new(closed_key, "BTC/USDT", "6200");
    let closed_app = cancel_approval(&sc, &cncl2_key, &closed_req, 1)?;
    let closed_guard = BinanceWriteGuard {
        policy: &pol,
        approval: &closed_app,
        intent_key: &cncl2_key,
        scope: &sc,
    };
    assert!(matches!(
        rt.block_on(client.cancel_order(&closed_guard, &closed_req, &ledger, &clk, deadline()?)),
        Err(BinanceOrderError::PreSendRejected { ref reason }) if reason == "binance_cancel_order_already_closed"
    ));

    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs.first().map(|r| r.method.as_str()), Some("DELETE"));
    assert_eq!(reqs.first().map(|r| r.path.as_str()), Some("/api/v3/order"));
    Ok(())
}
