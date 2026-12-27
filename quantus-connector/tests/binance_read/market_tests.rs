use qb_types::{Currency, Observed, Price, Qty};
use quantus_connector::{ConnectorError, Mode, Product, Venue};
use rust_decimal::Decimal;

use crate::server::{
    build_broker, clock, crypto_instrument, deadline, json_ok, runtime, scope,
    MockBinanceReadServer, TestResult,
};

#[test]
fn binance_quote_spot_and_linear_parse_exact_price_and_close_time() -> TestResult {
    let (clk, _) = clock()?;
    let spot_srv = MockBinanceReadServer::start(vec![json_ok(
        r#"{"symbol":"BTCUSDT","lastPrice":"91234.50","bidPrice":"91234.00","askPrice":"91235.00","closeTime":1763769600000}"#,
    )])?;
    let lin_srv = MockBinanceReadServer::start(vec![json_ok(
        r#"{"symbol":"BTCUSDT","lastPrice":"91240.10","closeTime":1763769605000}"#,
    )])?;
    let broker = build_broker(Some(&spot_srv.origin), Some(&lin_srv.origin))?;
    let rt = runtime()?;

    let spot_inst = crypto_instrument(Product::Spot, "BTC/USDT", "USDT")?;
    let spot_q = rt.block_on(broker.quote(
        &scope(Product::Spot, Mode::Paper),
        &spot_inst,
        &clk,
        deadline()?,
    ))?;
    let Observed::Known(q) = spot_q else {
        return Err("expected known spot quote".into());
    };
    assert_eq!(q.provider, Venue::Binance);
    assert_eq!(q.product, Product::Spot);
    assert_eq!(q.symbol, "BTC/USDT");
    assert_eq!(q.price, Price::parse("91234.5", Currency::new("USDT")?)?);
    assert_eq!(q.observed_at.utc().unix_timestamp(), 1_763_769_600);

    let lin_inst = crypto_instrument(Product::Linear, "BTC/USDT:USDT", "USDT")?;
    let lin_q = rt.block_on(broker.quote(
        &scope(Product::Linear, Mode::Demo),
        &lin_inst,
        &clk,
        deadline()?,
    ))?;
    let Observed::Known(lq) = lin_q else {
        return Err("expected known linear quote".into());
    };
    assert_eq!(lq.product, Product::Linear);
    assert_eq!(lq.symbol, "BTC/USDT:USDT");
    assert_eq!(lq.price, Price::parse("91240.1", Currency::new("USDT")?)?);
    assert_eq!(lq.observed_at.utc().unix_timestamp(), 1_763_769_605);

    let spot_reqs = spot_srv.finish()?;
    let lin_reqs = lin_srv.finish()?;
    assert_eq!(spot_reqs.len(), 1);
    assert_eq!(
        spot_reqs.first().map(|r| r.path.as_str()),
        Some("/api/v3/ticker/24hr")
    );
    assert_eq!(
        spot_reqs.first().and_then(|r| r.param("symbol")),
        Some("BTCUSDT")
    );
    assert!(!spot_reqs
        .first()
        .is_some_and(|r| r.has_header("x-mbx-apikey")));
    assert_eq!(
        lin_reqs.first().map(|r| r.path.as_str()),
        Some("/fapi/v1/ticker/24hr")
    );
    Ok(())
}

#[test]
fn binance_quote_rejects_mismatched_currency_before_http_and_bad_payload_as_unknown() -> TestResult
{
    let (clk, _) = clock()?;
    let srv = MockBinanceReadServer::start(vec![
        json_ok(r#"{"symbol":"ETHUSDT","lastPrice":"3000.0","closeTime":1763769600000}"#),
        json_ok(r#"{"symbol":"BTCUSDT","lastPrice":"0","closeTime":1763769600000}"#),
        json_ok(r#"{"symbol":"BTCUSDT","lastPrice":"90000","closeTime":0}"#),
    ])?;
    let broker = build_broker(Some(&srv.origin), None)?;
    let rt = runtime()?;

    let bad_ccy = crypto_instrument(Product::Spot, "BTC/USDT", "USDC")?;
    let err = rt.block_on(broker.quote(
        &scope(Product::Spot, Mode::Paper),
        &bad_ccy,
        &clk,
        deadline()?,
    ));
    assert!(matches!(err, Err(ConnectorError::Unsupported { .. })));

    let good_inst = crypto_instrument(Product::Spot, "BTC/USDT", "USDT")?;
    for _ in 0..3 {
        let obs = rt.block_on(broker.quote(
            &scope(Product::Spot, Mode::Paper),
            &good_inst,
            &clk,
            deadline()?,
        ))?;
        assert!(matches!(obs, Observed::Unknown { .. }));
    }
    assert_eq!(srv.finish()?.len(), 3);
    Ok(())
}

#[test]
fn binance_order_book_spot_and_linear_parse_levels_and_reject_invalid_limit() -> TestResult {
    let (clk, _) = clock()?;
    let spot_srv = MockBinanceReadServer::start(vec![json_ok(
        r#"{"lastUpdateId":1027024,"bids":[["91000.50","1.25000"]],"asks":[["91001.00","0.75000"]]}"#,
    )])?;
    let lin_srv = MockBinanceReadServer::start(vec![json_ok(
        r#"{"lastUpdateId":555001,"bids":[["91010.0","2.5"]],"asks":[["91010.5","1.5"]]}"#,
    )])?;
    let broker = build_broker(Some(&spot_srv.origin), Some(&lin_srv.origin))?;
    let rt = runtime()?;

    let bad_limit = rt.block_on(broker.binance_order_book(
        &scope(Product::Spot, Mode::Paper),
        "BTC/USDT",
        Some(0),
        &clk,
        deadline()?,
    ));
    assert!(matches!(
        bad_limit,
        Err(ConnectorError::InvalidConfig { .. })
    ));

    let Observed::Known(spot_book) = rt.block_on(broker.binance_order_book(
        &scope(Product::Spot, Mode::Paper),
        "BTC/USDT",
        Some(5),
        &clk,
        deadline()?,
    ))?
    else {
        return Err("expected spot order book".into());
    };
    assert_eq!(spot_book.last_update_id, Some(1_027_024));
    assert_eq!(spot_book.bids.len(), 1);
    assert_eq!(
        spot_book.bids.first().map(|l| &l.qty),
        Some(&Qty::parse("1.25")?)
    );
    assert_eq!(
        spot_book.asks.first().map(|l| &l.price),
        Some(&Price::parse("91001", Currency::new("USDT")?)?)
    );

    let Observed::Known(lin_book) = rt.block_on(broker.binance_order_book(
        &scope(Product::Linear, Mode::Paper),
        "BTC/USDT:USDT",
        None,
        &clk,
        deadline()?,
    ))?
    else {
        return Err("expected linear order book".into());
    };
    assert_eq!(lin_book.last_update_id, Some(555_001));

    let s_reqs = spot_srv.finish()?;
    let l_reqs = lin_srv.finish()?;
    assert_eq!(
        s_reqs.first().map(|r| r.path.as_str()),
        Some("/api/v3/depth")
    );
    assert_eq!(s_reqs.first().and_then(|r| r.param("limit")), Some("5"));
    assert_eq!(
        l_reqs.first().map(|r| r.path.as_str()),
        Some("/fapi/v1/depth")
    );
    assert_eq!(l_reqs.first().and_then(|r| r.param("limit")), Some("20"));
    Ok(())
}

#[test]
fn binance_exchange_rules_parse_spot_notional_and_linear_min_notional() -> TestResult {
    let (clk, _) = clock()?;
    let spot_info = r#"{"timezone":"UTC","serverTime":1788064444592,"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","quoteOrderQtyMarketAllowed":true,"filters":[{"filterType":"PRICE_FILTER","tickSize":"0.01000000"},{"filterType":"LOT_SIZE","minQty":"0.00001000","stepSize":"0.00001000"},{"filterType":"NOTIONAL","minNotional":"5.00000000"}]}]}"#;
    let linear_info = r#"{"timezone":"UTC","serverTime":1787909815466,"symbols":[{"symbol":"BTCUSDT","status":"TRADING","baseAsset":"BTC","quoteAsset":"USDT","filters":[{"filterType":"PRICE_FILTER","tickSize":"0.10"},{"filterType":"LOT_SIZE","minQty":"0.001","stepSize":"0.001"},{"filterType":"MIN_NOTIONAL","notional":"50"}]},{"symbol":"ETHUSDT","status":"TRADING","baseAsset":"ETH","quoteAsset":"USDT","filters":[{"filterType":"PRICE_FILTER","tickSize":"0.01"},{"filterType":"LOT_SIZE","minQty":"0.001","stepSize":"0.001"},{"filterType":"MIN_NOTIONAL","notional":"20"}]}]}"#;
    let spot_srv = MockBinanceReadServer::start(vec![json_ok(spot_info)])?;
    let lin_srv = MockBinanceReadServer::start(vec![json_ok(linear_info), json_ok(linear_info)])?;
    let broker = build_broker(Some(&spot_srv.origin), Some(&lin_srv.origin))?;
    let rt = runtime()?;

    let Observed::Known(spot_rules) = rt.block_on(broker.binance_exchange_rules(
        &scope(Product::Spot, Mode::Paper),
        Some("BTC/USDT"),
        &clk,
        deadline()?,
    ))?
    else {
        return Err("expected spot rules".into());
    };
    let btc = spot_rules.first().ok_or("missing spot BTC rule")?;
    assert_eq!(btc.symbol, "BTC/USDT");
    assert!(btc.active && btc.quote_order_qty_allowed);
    assert_eq!(btc.tick_size, Some(Decimal::from_str_exact("0.01")?));
    assert_eq!(btc.step_size, Some(Decimal::from_str_exact("0.00001")?));
    assert_eq!(btc.min_qty, Some(Decimal::from_str_exact("0.00001")?));
    assert_eq!(btc.min_notional, Some(Decimal::from_str_exact("5")?));

    let Observed::Known(lin_rules) = rt.block_on(broker.binance_exchange_rules(
        &scope(Product::Linear, Mode::Paper),
        None,
        &clk,
        deadline()?,
    ))?
    else {
        return Err("expected linear rules".into());
    };
    assert_eq!(lin_rules.len(), 2);
    let lin_btc = lin_rules.first().ok_or("missing linear BTC rule")?;
    assert_eq!(lin_btc.symbol, "BTC/USDT:USDT");
    assert_eq!(lin_btc.tick_size, Some(Decimal::from_str_exact("0.1")?));
    assert_eq!(lin_btc.min_notional, Some(Decimal::from_str_exact("50")?));

    let missing = rt.block_on(broker.binance_exchange_rules(
        &scope(Product::Linear, Mode::Paper),
        Some("SOL/USDT:USDT"),
        &clk,
        deadline()?,
    ))?;
    assert!(matches!(missing, Observed::Unknown { .. }));
    assert_eq!(
        spot_srv.finish()?.first().map(|r| r.path.as_str()),
        Some("/api/v3/exchangeInfo")
    );
    assert_eq!(
        lin_srv.finish()?.first().map(|r| r.path.as_str()),
        Some("/fapi/v1/exchangeInfo")
    );
    Ok(())
}

#[test]
fn binance_funding_rate_linear_parses_and_spot_rejected_with_zero_http() -> TestResult {
    let (clk, _) = clock()?;
    let spot_srv = MockBinanceReadServer::start(Vec::new())?;
    let lin_srv = MockBinanceReadServer::start(vec![json_ok(
        r#"{"symbol":"BTCUSDT","markPrice":"78075.90000000","indexPrice":"78104.97108696","lastFundingRate":"0.00009828","nextFundingTime":1788076800000,"time":1788064444000}"#,
    )])?;
    let broker = build_broker(Some(&spot_srv.origin), Some(&lin_srv.origin))?;
    let rt = runtime()?;

    let spot_err = rt.block_on(broker.binance_funding_rate(
        &scope(Product::Spot, Mode::Paper),
        "BTC/USDT",
        &clk,
        deadline()?,
    ));
    assert!(matches!(spot_err, Err(ConnectorError::Unsupported { .. })));
    assert!(spot_srv.finish()?.is_empty());

    let Observed::Known(fr) = rt.block_on(broker.binance_funding_rate(
        &scope(Product::Linear, Mode::Paper),
        "BTC/USDT:USDT",
        &clk,
        deadline()?,
    ))?
    else {
        return Err("expected linear funding rate".into());
    };
    assert_eq!(fr.symbol, "BTC/USDT:USDT");
    assert_eq!(fr.last_funding_rate, Decimal::from_str_exact("0.00009828")?);
    assert_eq!(fr.next_funding_time_ms, 1_788_076_800_000);
    assert_eq!(fr.interval_hours, 8);
    assert_eq!(fr.observed_at.utc().unix_timestamp(), 1_788_064_444);

    let reqs = lin_srv.finish()?;
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs.first().map(|r| r.path.as_str()),
        Some("/fapi/v1/premiumIndex")
    );
    assert_eq!(
        reqs.first().and_then(|r| r.param("symbol")),
        Some("BTCUSDT")
    );
    Ok(())
}
