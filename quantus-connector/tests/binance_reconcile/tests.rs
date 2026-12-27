use qb_types::{Observed, Qty};
use quantus_connector::{BinanceReconcileTarget, Mode, OrderSide, Product, ReconcileStatus};

use crate::{
    ledger::{
        build_broker, deadline, fixed_clock, intent, runtime, scope, ReconcileLedger, TestResult,
    },
    server::{json_ok, MockBinanceReconcileServer},
};

#[test]
fn binance_spot_reconcile_partial_then_cancel_preserves_conservation_and_dedups_fills() -> TestResult
{
    let clk = fixed_clock()?;
    let srv = MockBinanceReconcileServer::start(vec![
        // Pass 1: PARTIALLY_FILLED 0.4 / 1.0
        json_ok(
            r#"{"symbol":"BTCUSDT","orderId":11001,"clientOrderId":"cid-rec-1","side":"BUY","type":"LIMIT","status":"PARTIALLY_FILLED","origQty":"1.0","executedQty":"0.4","price":"90000","updateTime":1763769600000}"#,
        ),
        json_ok(
            r#"[{"id":101,"orderId":11001,"symbol":"BTCUSDT","price":"90000","qty":"0.4","commission":"0.001","commissionAsset":"BTC","time":1763769600000,"isBuyer":true}]"#,
        ),
        // Pass 2: CANCELED with duplicate trade 101 + new trade 102 (0.25) -> filled=0.65, cancelled=0.35, remaining=0
        json_ok(
            r#"{"symbol":"BTCUSDT","orderId":11001,"clientOrderId":"cid-rec-1","side":"BUY","type":"LIMIT","status":"CANCELED","origQty":"1.0","executedQty":"0.65","price":"90000","updateTime":1763769610000}"#,
        ),
        json_ok(
            r#"[
                {"id":101,"orderId":11001,"symbol":"BTCUSDT","price":"90000","qty":"0.4","commission":"0.001","commissionAsset":"BTC","time":1763769600000,"isBuyer":true},
                {"id":102,"orderId":11001,"symbol":"BTCUSDT","price":"89950","qty":"0.25","commission":"0.0005","commissionAsset":"BTC","time":1763769605000,"isBuyer":true}
            ]"#,
        ),
    ])?;
    let broker = build_broker(Some(&srv.origin), None)?;
    let ledger = ReconcileLedger::new();
    let rt = runtime()?;
    let sc = scope(Product::Spot, Mode::Paper);
    let key = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, 1);
    ledger.seed_accepted(key.clone(), "cid-rec-1", "11001", "1.0", "USDT")?;
    let target = BinanceReconcileTarget::new(key.clone(), "BTC/USDT");

    let Observed::Known(s1) =
        rt.block_on(broker.binance_reconcile_order(&sc, &target, &ledger, &clk, deadline()?))?
    else {
        return Err("expected known reconcile pass 1".into());
    };
    assert_eq!(s1.status, ReconcileStatus::Open);
    assert_eq!(s1.accepted_qty, Qty::parse("1")?);
    assert_eq!(s1.cumulative_filled, Qty::parse("0.4")?);
    assert_eq!(s1.confirmed_cancelled, Qty::parse("0")?);
    assert_eq!(s1.open_remaining, Qty::parse("0.6")?);
    assert_eq!(s1.fills.len(), 1);

    let Observed::Known(s2) =
        rt.block_on(broker.binance_reconcile_order(&sc, &target, &ledger, &clk, deadline()?))?
    else {
        return Err("expected known reconcile pass 2".into());
    };
    assert_eq!(s2.status, ReconcileStatus::Closed);
    assert_eq!(s2.accepted_qty, Qty::parse("1")?);
    assert_eq!(s2.cumulative_filled, Qty::parse("0.65")?);
    assert_eq!(s2.confirmed_cancelled, Qty::parse("0.35")?);
    assert_eq!(s2.open_remaining, Qty::parse("0")?);
    assert_eq!(s2.fills.len(), 2);
    assert_eq!(s2.cancels.len(), 1);
    assert_eq!(ledger.save_calls(), 2);

    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 4);
    assert!(reqs.iter().all(|r| r.api_key_valid && r.sig_valid));
    assert_eq!(reqs.first().map(|r| r.path.as_str()), Some("/api/v3/order"));
    assert_eq!(
        reqs.first().and_then(|r| r.param("origClientOrderId")),
        Some("cid-rec-1")
    );
    assert_eq!(
        reqs.get(1).map(|r| r.path.as_str()),
        Some("/api/v3/myTrades")
    );
    assert_eq!(reqs.get(1).and_then(|r| r.param("orderId")), Some("11001"));
    Ok(())
}

#[test]
fn binance_linear_full_fill_and_spot_quote_budget_reconcile_pass_conservation() -> TestResult {
    let clk = fixed_clock()?;
    let lin_srv = MockBinanceReconcileServer::start(vec![
        json_ok(
            r#"{"symbol":"BTCUSDT","orderId":22001,"clientOrderId":"cid-lin-full","side":"SELL","type":"MARKET","status":"FILLED","origQty":"0.5","executedQty":"0.5","updateTime":1763769600000}"#,
        ),
        json_ok(
            r#"[{"id":501,"orderId":22001,"symbol":"BTCUSDT","price":"91000","qty":"0.3","side":"SELL","time":1763769600000},{"id":502,"orderId":22001,"symbol":"BTCUSDT","price":"91010","qty":"0.2","side":"SELL","time":1763769601000}]"#,
        ),
    ])?;
    let spot_srv = MockBinanceReconcileServer::start(vec![
        json_ok(
            r#"{"symbol":"BTCUSDT","orderId":33001,"clientOrderId":"cid-qbuy","side":"BUY","type":"MARKET","status":"FILLED","origQty":"0.002","executedQty":"0.002","origQuoteOrderQty":"180.0","cummulativeQuoteQty":"180.0","updateTime":1763769600000}"#,
        ),
        json_ok(
            r#"[{"id":701,"orderId":33001,"symbol":"BTCUSDT","price":"90000","qty":"0.002","isBuyer":true,"time":1763769600000}]"#,
        ),
    ])?;
    let broker = build_broker(Some(&spot_srv.origin), Some(&lin_srv.origin))?;
    let ledger = ReconcileLedger::new();
    let rt = runtime()?;

    // Linear full fill
    let lin_sc = scope(Product::Linear, Mode::Demo);
    let lin_key = intent(&lin_sc.account_ref, "BTC/USDT:USDT", OrderSide::Sell, 1);
    ledger.seed_accepted(lin_key.clone(), "cid-lin-full", "22001", "0.5", "USDT")?;
    let lin_target = BinanceReconcileTarget::new(lin_key, "BTC/USDT:USDT").with_order_id("22001");
    let Observed::Known(lin_snap) = rt.block_on(broker.binance_reconcile_order(
        &lin_sc,
        &lin_target,
        &ledger,
        &clk,
        deadline()?,
    ))?
    else {
        return Err("expected linear filled reconcile".into());
    };
    assert_eq!(lin_snap.status, ReconcileStatus::Closed);
    assert_eq!(lin_snap.cumulative_filled, Qty::parse("0.5")?);
    assert_eq!(lin_snap.open_remaining, Qty::parse("0")?);

    // Spot quoteOrderQty market buy reconcile (requested_qty is 180 USDT budget, origQty is 0.002 BTC)
    let spot_sc = scope(Product::Spot, Mode::Paper);
    let spot_key = intent(&spot_sc.account_ref, "BTC/USDT", OrderSide::Buy, 2);
    ledger.seed_accepted(spot_key.clone(), "cid-qbuy", "33001", "180", "USDT")?;
    let spot_target = BinanceReconcileTarget::new(spot_key, "BTC/USDT");
    let Observed::Known(spot_snap) = rt.block_on(broker.binance_reconcile_order(
        &spot_sc,
        &spot_target,
        &ledger,
        &clk,
        deadline()?,
    ))?
    else {
        return Err("expected spot quote-budget reconcile".into());
    };
    assert_eq!(spot_snap.status, ReconcileStatus::Closed);
    assert_eq!(spot_snap.accepted_qty, Qty::parse("0.002")?);
    assert_eq!(spot_snap.cumulative_filled, Qty::parse("0.002")?);

    let l_reqs = lin_srv.finish()?;
    assert_eq!(
        l_reqs.get(1).map(|r| r.path.as_str()),
        Some("/fapi/v1/userTrades")
    );
    assert_eq!(spot_srv.finish()?.len(), 2);
    Ok(())
}
