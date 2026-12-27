use qb_types::{Observed, Qty};
use quantus_connector::{
    BinanceReconcileTarget, ConnectorError, Mode, OrderSide, Product, ReconcileStatus,
};

use crate::{
    ledger::{
        build_broker, deadline, fixed_clock, intent, runtime, scope, ReconcileLedger, TestResult,
    },
    server::{json_ok, json_status, MockBinanceReconcileServer, MockReply},
};

#[test]
fn binance_reconcile_rejects_regression_conflict_and_conservation_mismatch() -> TestResult {
    let clk = fixed_clock()?;
    let srv = MockBinanceReconcileServer::start(vec![
        json_ok(
            r#"{"symbol":"BTCUSDT","orderId":44001,"clientOrderId":"cid-f-1","side":"BUY","type":"LIMIT","status":"PARTIALLY_FILLED","origQty":"1.0","executedQty":"0.5","price":"90000","updateTime":1763769600000}"#,
        ),
        json_ok(
            r#"[{"id":901,"orderId":44001,"symbol":"BTCUSDT","price":"90000","qty":"0.5","isBuyer":true,"time":1763769600000}]"#,
        ),
        json_ok(
            r#"{"symbol":"BTCUSDT","orderId":44001,"clientOrderId":"cid-f-1","side":"BUY","type":"LIMIT","status":"PARTIALLY_FILLED","origQty":"1.0","executedQty":"0.3","price":"90000","updateTime":1763769610000}"#,
        ),
        json_ok(
            r#"[{"id":901,"orderId":44001,"symbol":"BTCUSDT","price":"90000","qty":"0.3","isBuyer":true,"time":1763769600000}]"#,
        ),
        json_ok(
            r#"{"symbol":"BTCUSDT","orderId":44001,"clientOrderId":"cid-f-1","side":"BUY","type":"LIMIT","status":"PARTIALLY_FILLED","origQty":"1.0","executedQty":"0.5","price":"90000","updateTime":1763769620000}"#,
        ),
        json_ok(
            r#"[{"id":901,"orderId":44001,"symbol":"BTCUSDT","price":"91000","qty":"0.5","isBuyer":true,"time":1763769600000}]"#,
        ),
        json_ok(
            r#"{"symbol":"BTCUSDT","orderId":44001,"clientOrderId":"cid-f-1","side":"BUY","type":"LIMIT","status":"PARTIALLY_FILLED","origQty":"1.0","executedQty":"0.8","price":"90000","updateTime":1763769630000}"#,
        ),
        json_ok(
            r#"[{"id":901,"orderId":44001,"symbol":"BTCUSDT","price":"90000","qty":"0.5","isBuyer":true,"time":1763769600000}]"#,
        ),
    ])?;
    let broker = build_broker(Some(&srv.origin), None)?;
    let ledger = ReconcileLedger::new();
    let rt = runtime()?;
    let sc = scope(Product::Spot, Mode::Paper);
    let key = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, 1);
    ledger.seed_accepted(key.clone(), "cid-f-1", "44001", "1.0", "USDT")?;
    let target = BinanceReconcileTarget::new(key, "BTC/USDT");

    let Observed::Known(s1) =
        rt.block_on(broker.binance_reconcile_order(&sc, &target, &ledger, &clk, deadline()?))?
    else {
        return Err("expected initial reconcile success".into());
    };
    assert_eq!(s1.cumulative_filled, Qty::parse("0.5")?);

    let reg =
        rt.block_on(broker.binance_reconcile_order(&sc, &target, &ledger, &clk, deadline()?))?;
    assert!(matches!(
        reg,
        Observed::Unknown { ref reason } if reason == "binance_reconcile_non_monotonic_fill"
    ));

    let dup =
        rt.block_on(broker.binance_reconcile_order(&sc, &target, &ledger, &clk, deadline()?))?;
    assert!(matches!(
        dup,
        Observed::Unknown { ref reason } if reason == "binance_reconcile_conflicting_duplicate_fill"
    ));

    let mis =
        rt.block_on(broker.binance_reconcile_order(&sc, &target, &ledger, &clk, deadline()?))?;
    assert!(matches!(
        mis,
        Observed::Unknown { ref reason } if reason == "binance_reconcile_fills_mismatch_executed_qty"
    ));
    assert_eq!(ledger.save_calls(), 1);
    assert_eq!(srv.finish()?.len(), 8);
    Ok(())
}

#[test]
fn binance_reconcile_save_failure_returns_unknown_and_preserves_prior_snapshot() -> TestResult {
    let clk = fixed_clock()?;
    let srv = MockBinanceReconcileServer::start(vec![
        json_ok(
            r#"{"symbol":"BTCUSDT","orderId":44001,"clientOrderId":"cid-f-1","side":"BUY","type":"LIMIT","status":"PARTIALLY_FILLED","origQty":"1.0","executedQty":"0.5","price":"90000","updateTime":1763769600000}"#,
        ),
        json_ok(
            r#"[{"id":901,"orderId":44001,"symbol":"BTCUSDT","price":"90000","qty":"0.5","isBuyer":true,"time":1763769600000}]"#,
        ),
        json_ok(
            r#"{"symbol":"BTCUSDT","orderId":44001,"clientOrderId":"cid-f-1","side":"BUY","type":"LIMIT","status":"FILLED","origQty":"1.0","executedQty":"1.0","price":"90000","updateTime":1763769640000}"#,
        ),
        json_ok(
            r#"[{"id":901,"orderId":44001,"symbol":"BTCUSDT","price":"90000","qty":"0.5","isBuyer":true,"time":1763769600000},{"id":902,"orderId":44001,"symbol":"BTCUSDT","price":"90100","qty":"0.5","isBuyer":true,"time":1763769635000}]"#,
        ),
    ])?;
    let broker = build_broker(Some(&srv.origin), None)?;
    let ledger = ReconcileLedger::new();
    let rt = runtime()?;
    let sc = scope(Product::Spot, Mode::Paper);
    let key = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, 1);
    ledger.seed_accepted(key.clone(), "cid-f-1", "44001", "1.0", "USDT")?;
    let target = BinanceReconcileTarget::new(key.clone(), "BTC/USDT");

    drop(rt.block_on(broker.binance_reconcile_order(&sc, &target, &ledger, &clk, deadline()?))?);
    ledger.inject_next_save_failure("sqlite_busy");
    let save_err =
        rt.block_on(broker.binance_reconcile_order(&sc, &target, &ledger, &clk, deadline()?))?;
    assert!(matches!(
        save_err,
        Observed::Unknown { ref reason } if reason.contains("binance_reconcile_ledger_save_failed")
    ));
    let preserved = ledger
        .snapshot(&key)
        .and_then(|r| r.reconciled)
        .ok_or("prior snapshot lost")?;
    assert_eq!(preserved.status, ReconcileStatus::Open);
    assert_eq!(preserved.cumulative_filled, Qty::parse("0.5")?);
    assert_eq!(srv.finish()?.len(), 4);
    Ok(())
}

#[test]
fn binance_reconcile_blocks_live_mode_and_handles_http_faults() -> TestResult {
    let clk = fixed_clock()?;
    let srv = MockBinanceReconcileServer::start(vec![
        json_status(429, r#"{"code":-1003,"msg":"rate limited"}"#),
        MockReply::DropTcp,
    ])?;
    let broker = build_broker(Some(&srv.origin), None)?;
    let ledger = ReconcileLedger::new();
    let rt = runtime()?;
    let sc = scope(Product::Spot, Mode::Paper);
    let key = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, 5);
    ledger.seed_accepted(key.clone(), "cid-f-2", "55001", "1.0", "USDT")?;
    let target = BinanceReconcileTarget::new(key, "BTC/USDT");

    let live_err = rt.block_on(broker.binance_reconcile_order(
        &scope(Product::Spot, Mode::Live),
        &target,
        &ledger,
        &clk,
        deadline()?,
    ));
    assert!(matches!(live_err, Err(ConnectorError::Unsupported { .. })));

    let rate_limited =
        rt.block_on(broker.binance_reconcile_order(&sc, &target, &ledger, &clk, deadline()?))?;
    assert!(matches!(rate_limited, Observed::Unknown { .. }));

    let dropped =
        rt.block_on(broker.binance_reconcile_order(&sc, &target, &ledger, &clk, deadline()?))?;
    assert!(matches!(dropped, Observed::Unknown { .. }));

    assert_eq!(ledger.save_calls(), 0);
    assert_eq!(srv.finish()?.len(), 2);
    Ok(())
}
