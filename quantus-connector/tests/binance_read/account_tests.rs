use qb_types::{Currency, Money, Observed, Price, Qty};
use quantus_connector::{
    BinanceAlgoExitKind, BinanceExchangeOrderState, BinanceMarginType, BinanceMyTradesQuery,
    BinanceOrderLookup, BinancePositionDirection, BinancePositionSide, ConnectorError, Mode,
    OrderSide, Product,
};

use crate::server::{
    build_broker, clock, deadline, json_ok, runtime, scope, MockBinanceReadServer, TestResult,
    EXPECTED_TS_MS,
};

#[test]
fn binance_positions_linear_skips_flat_and_spot_rejected_with_zero_http() -> TestResult {
    let (clk, _) = clock()?;
    let spot_srv = MockBinanceReadServer::start(Vec::new())?;
    let lin_srv = MockBinanceReadServer::start(vec![json_ok(
        r#"[
            {"symbol":"BTCUSDT","positionAmt":"0.500","positionSide":"BOTH","entryPrice":"70000.0","unRealizedProfit":"100.5","leverage":"10","liquidationPrice":"60000.0","marginType":"isolated","updateTime":1700000000000},
            {"symbol":"ETHUSDT","positionAmt":"-2.000","positionSide":"BOTH","entryPrice":"3000.0","unRealizedProfit":"-10.0","leverage":"5","liquidationPrice":"0","marginType":"cross","updateTime":1700000000000},
            {"symbol":"SOLUSDT","positionAmt":"0","entryPrice":"0.0","unRealizedProfit":"0","leverage":"20","liquidationPrice":"0","updateTime":0}
        ]"#,
    )])?;
    let broker = build_broker(Some(&spot_srv.origin), Some(&lin_srv.origin))?;
    let rt = runtime()?;

    let spot_err = rt.block_on(broker.binance_positions(
        &scope(Product::Spot, Mode::Paper),
        None,
        &clk,
        deadline()?,
    ));
    assert!(matches!(spot_err, Err(ConnectorError::Unsupported { .. })));
    assert!(spot_srv.finish()?.is_empty());

    let Observed::Known(positions) = rt.block_on(broker.binance_positions(
        &scope(Product::Linear, Mode::Paper),
        None,
        &clk,
        deadline()?,
    ))?
    else {
        return Err("expected linear positions".into());
    };
    assert_eq!(positions.len(), 2);
    let btc = positions.first().ok_or("missing btc position")?;
    assert_eq!(btc.symbol, "BTC/USDT:USDT");
    assert_eq!(btc.direction, BinancePositionDirection::Long);
    assert_eq!(btc.position_side, Some(BinancePositionSide::Both));
    assert_eq!(btc.size, Qty::parse("0.5")?);
    assert_eq!(btc.margin_type, Some(BinanceMarginType::Isolated));
    assert_eq!(
        btc.liquidation_price,
        Some(Price::parse("60000", Currency::new("USDT")?)?)
    );
    let eth = positions.get(1).ok_or("missing eth position")?;
    assert_eq!(eth.direction, BinancePositionDirection::Short);
    assert_eq!(eth.size, Qty::parse("2")?);
    assert_eq!(eth.liquidation_price, None);
    assert_eq!(eth.margin_type, Some(BinanceMarginType::Cross));

    let reqs = lin_srv.finish()?;
    let req = reqs.first().ok_or("missing req")?;
    assert_eq!(req.path, "/fapi/v2/positionRisk");
    assert!(req.api_key_valid && req.sig_valid);
    assert_eq!(req.param("timestamp"), Some(EXPECTED_TS_MS));
    assert_eq!(req.param("recvWindow"), Some("5000"));
    Ok(())
}

#[test]
fn binance_order_status_and_open_orders_spot_and_linear_work_and_validate_lookup() -> TestResult {
    let (clk, _) = clock()?;
    let spot_srv = MockBinanceReadServer::start(vec![
        json_ok(
            r#"{"symbol":"BTCUSDT","orderId":100234,"clientOrderId":"cid-spot-1","side":"BUY","type":"LIMIT","status":"PARTIALLY_FILLED","origQty":"0.50","executedQty":"0.20","price":"90000.00","updateTime":1763769600000}"#,
        ),
        json_ok(
            r#"[{"symbol":"BTCUSDT","orderId":100234,"clientOrderId":"cid-spot-1","side":"BUY","type":"LIMIT","status":"NEW","origQty":"0.50","executedQty":"0","price":"90000.00","time":1763769600000}]"#,
        ),
    ])?;
    let lin_srv = MockBinanceReadServer::start(vec![json_ok(
        r#"{"symbol":"BTCUSDT","orderId":888111,"clientOrderId":"cid-lin-1","side":"SELL","type":"LIMIT","status":"NEW","origQty":"1.0","executedQty":"0","price":"95000.0","reduceOnly":true,"positionSide":"BOTH","updateTime":1763769600000}"#,
    )])?;
    let broker = build_broker(Some(&spot_srv.origin), Some(&lin_srv.origin))?;
    let rt = runtime()?;

    let invalid_lookup = BinanceOrderLookup {
        symbol: "BTC/USDT".to_owned(),
        order_id: None,
        orig_client_order_id: None,
    };
    let bad = rt.block_on(broker.binance_order_status(
        &scope(Product::Spot, Mode::Paper),
        &invalid_lookup,
        &clk,
        deadline()?,
    ));
    assert!(matches!(bad, Err(ConnectorError::InvalidConfig { .. })));

    let Observed::Known(spot_ord) = rt.block_on(broker.binance_order_status(
        &scope(Product::Spot, Mode::Paper),
        &BinanceOrderLookup::by_client_order_id("BTC/USDT", "cid-spot-1"),
        &clk,
        deadline()?,
    ))?
    else {
        return Err("expected spot order status".into());
    };
    assert_eq!(spot_ord.order_id, "100234");
    assert_eq!(spot_ord.state, BinanceExchangeOrderState::PartiallyFilled);

    let Observed::Known(open_orders) = rt.block_on(broker.binance_open_orders(
        &scope(Product::Spot, Mode::Paper),
        Some("BTC/USDT"),
        &clk,
        deadline()?,
    ))?
    else {
        return Err("expected spot open orders".into());
    };
    assert_eq!(open_orders.len(), 1);

    let Observed::Known(lin_ord) = rt.block_on(broker.binance_order_status(
        &scope(Product::Linear, Mode::Paper),
        &BinanceOrderLookup::by_order_id("BTC/USDT:USDT", "888111"),
        &clk,
        deadline()?,
    ))?
    else {
        return Err("expected linear order status".into());
    };
    assert!(lin_ord.reduce_only);
    assert_eq!(lin_ord.position_side, Some(BinancePositionSide::Both));

    let s_reqs = spot_srv.finish()?;
    assert_eq!(s_reqs.len(), 2);
    assert_eq!(
        s_reqs.first().and_then(|r| r.param("origClientOrderId")),
        Some("cid-spot-1")
    );
    assert_eq!(
        s_reqs.get(1).map(|r| r.path.as_str()),
        Some("/api/v3/openOrders")
    );
    let l_reqs = lin_srv.finish()?;
    assert_eq!(
        l_reqs.first().map(|r| r.path.as_str()),
        Some("/fapi/v1/order")
    );
    assert_eq!(
        l_reqs.first().and_then(|r| r.param("orderId")),
        Some("888111")
    );
    Ok(())
}

#[test]
fn binance_my_trades_handles_spot_is_buyer_and_linear_side() -> TestResult {
    let (clk, _) = clock()?;
    let spot_srv = MockBinanceReadServer::start(vec![json_ok(
        r#"[{"id":28457,"orderId":100234,"symbol":"BTCUSDT","price":"40000.01","qty":"0.25","commission":"0.01","commissionAsset":"BNB","time":1763769600000,"isBuyer":true}]"#,
    )])?;
    let lin_srv = MockBinanceReadServer::start(vec![json_ok(
        r#"[{"id":698759,"orderId":25851813,"symbol":"BTCUSDT","price":"78190.1","qty":"0.002","commission":"0.078","commissionAsset":"USDT","time":1763769600000,"side":"SELL"}]"#,
    )])?;
    let broker = build_broker(Some(&spot_srv.origin), Some(&lin_srv.origin))?;
    let rt = runtime()?;

    let Observed::Known(spot_trades) = rt.block_on(broker.binance_my_trades(
        &scope(Product::Spot, Mode::Paper),
        &BinanceMyTradesQuery::new("BTC/USDT").with_order_id("100234"),
        &clk,
        deadline()?,
    ))?
    else {
        return Err("expected spot trades".into());
    };
    let st = spot_trades.first().ok_or("missing spot trade")?;
    assert_eq!(st.trade_id, "28457");
    assert_eq!(st.side, OrderSide::Buy);
    assert_eq!(
        st.commission,
        Some(Money::parse("0.01", Currency::new("BNB")?)?)
    );

    let Observed::Known(lin_trades) = rt.block_on(
        broker.binance_my_trades(
            &scope(Product::Linear, Mode::Paper),
            &BinanceMyTradesQuery::new("BTC/USDT:USDT")
                .with_start_time_ms(1_763_769_600_000)
                .with_limit(50),
            &clk,
            deadline()?,
        ),
    )?
    else {
        return Err("expected linear trades".into());
    };
    let lt = lin_trades.first().ok_or("missing linear trade")?;
    assert_eq!(lt.side, OrderSide::Sell);
    assert_eq!(lt.order_id, "25851813");

    let s_reqs = spot_srv.finish()?;
    assert_eq!(
        s_reqs.first().map(|r| r.path.as_str()),
        Some("/api/v3/myTrades")
    );
    let l_reqs = lin_srv.finish()?;
    assert_eq!(
        l_reqs.first().map(|r| r.path.as_str()),
        Some("/fapi/v1/userTrades")
    );
    Ok(())
}

#[test]
fn binance_open_algo_orders_linear_parses_and_spot_rejected_with_zero_http() -> TestResult {
    let (clk, _) = clock()?;
    let spot_srv = MockBinanceReadServer::start(Vec::new())?;
    let lin_srv = MockBinanceReadServer::start(vec![json_ok(
        r#"[{"algoId":1,"clientAlgoId":"qslOwned","symbol":"BTCUSDT","orderType":"STOP_MARKET","side":"SELL","quantity":"0.4","triggerPrice":"87000","reduceOnly":true,"algoStatus":"NEW"}]"#,
    )])?;
    let broker = build_broker(Some(&spot_srv.origin), Some(&lin_srv.origin))?;
    let rt = runtime()?;

    let spot_algo_err = rt.block_on(broker.binance_open_algo_orders(
        &scope(Product::Spot, Mode::Paper),
        "BTC/USDT",
        &clk,
        deadline()?,
    ));
    assert!(matches!(
        spot_algo_err,
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(spot_srv.finish()?.is_empty());

    let Observed::Known(algos) = rt.block_on(broker.binance_open_algo_orders(
        &scope(Product::Linear, Mode::Paper),
        "BTC/USDT:USDT",
        &clk,
        deadline()?,
    ))?
    else {
        return Err("expected linear algo orders".into());
    };
    let algo = algos.first().ok_or("missing algo row")?;
    assert_eq!(algo.algo_id, "1");
    assert_eq!(algo.exit_kind, BinanceAlgoExitKind::StopMarket);
    assert!(algo.reduce_only);

    let l_reqs = lin_srv.finish()?;
    assert_eq!(l_reqs.len(), 1);
    assert_eq!(
        l_reqs.first().map(|r| r.path.as_str()),
        Some("/fapi/v1/openAlgoOrders")
    );
    assert_eq!(
        l_reqs.first().and_then(|r| r.param("algoType")),
        Some("CONDITIONAL")
    );
    Ok(())
}
