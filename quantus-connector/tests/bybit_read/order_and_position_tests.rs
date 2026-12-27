use qb_types::{Observed, Qty};
use quantus_connector::{
    BybitExchangeOrderState, BybitMarginMode, BybitOrderLookup, BybitPositionSide, ConnectorError,
    Mode, Product,
};

use crate::{
    server::{json_ok, json_status, MockBybitServer, MockReply},
    tests::{build_broker, bybit_scope, deadline, fixed_clock, runtime, TestResult},
};

#[test]
fn positions_use_account_margin_mode_and_block_cursor_cycle_and_unknown_side() -> TestResult {
    let server = MockBybitServer::start(vec![
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"marginMode":"ISOLATED_MARGIN","unifiedMarginStatus":3}}"#,
        ),
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[{"symbol":"BTCUSDT","side":"Buy","size":"0.25","avgPrice":"60000","leverage":"3","tradeMode":0,"liqPrice":"","unrealisedPnl":"12.5","updatedTime":"1700000000000"},{"symbol":"ETHUSDT","side":"","size":"0","avgPrice":"0","leverage":"3","tradeMode":0}],"nextPageCursor":"c2"}}"#,
        ),
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[{"symbol":"SOLUSDT","side":"Sell","size":"2","avgPrice":"150","leverage":"5","tradeMode":0,"liqPrice":"200","unrealisedPnl":"-4.25","updatedTime":"1700000001000"}],"nextPageCursor":""}}"#,
        ),
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"marginMode":"REGULAR_MARGIN","unifiedMarginStatus":4}}"#,
        ),
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[],"nextPageCursor":"loop"}}"#,
        ),
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[],"nextPageCursor":"loop"}}"#,
        ),
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"marginMode":"REGULAR_MARGIN","unifiedMarginStatus":4}}"#,
        ),
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[{"symbol":"BTCUSDT","side":"","size":"1"}]}}"#,
        ),
    ])?;
    let broker = build_broker(&server.origin)?;
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let linear_scope = bybit_scope(Product::Linear, Mode::Demo);

    let obs = rt.block_on(broker.bybit_positions(&linear_scope, None, &clock, deadline()?))?;
    match obs {
        Observed::Known(positions) => {
            assert_eq!(positions.len(), 2);
            let btc = positions.first().ok_or("missing btc")?;
            assert_eq!(btc.symbol, "BTC/USDT:USDT");
            assert_eq!(btc.side, BybitPositionSide::Long);
            assert_eq!(btc.size, Qty::parse("0.25")?);
            assert_eq!(btc.margin_mode, Some(BybitMarginMode::Isolated));
            let sol = positions.get(1).ok_or("missing sol")?;
            assert_eq!(sol.symbol, "SOL/USDT:USDT");
            assert_eq!(sol.side, BybitPositionSide::Short);
            assert_eq!(sol.margin_mode, Some(BybitMarginMode::Isolated));
        }
        Observed::Unknown { reason } => return Err(format!("unexpected unknown: {reason}").into()),
    }

    let cycle = rt.block_on(broker.bybit_positions(&linear_scope, None, &clock, deadline()?))?;
    assert!(matches!(cycle, Observed::Unknown { ref reason } if reason == "page_cursor_cycle"));

    let bad_side = rt.block_on(broker.bybit_positions(&linear_scope, None, &clock, deadline()?))?;
    assert!(
        matches!(bad_side, Observed::Unknown { ref reason } if reason == "bybit_position_unknown_side")
    );

    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 8);
    assert!(reqs.iter().all(|r| r.sig_valid));
    assert_eq!(
        reqs.get(1).map(|r| r.raw_query.as_str()),
        Some("category=linear&settleCoin=USDT&limit=200")
    );
    assert_eq!(
        reqs.get(2).map(|r| r.raw_query.as_str()),
        Some("category=linear&settleCoin=USDT&limit=200&cursor=c2")
    );
    Ok(())
}

#[test]
fn other_account_exposure_and_funding_rate_unsupported_zero_http() -> TestResult {
    let server = MockBybitServer::start(vec![
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"symbol":"BTCPERP","size":"0.1","side":"Buy"},{"symbol":"ETHPERP","size":"0"}],"nextPageCursor":""}}"#,
        ),
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"ord-usdc-1","symbol":"BTCPERP","orderStatus":"New"}],"nextPageCursor":""}}"#,
        ),
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"symbol":"BTCUSD","size":"5","side":"Sell"}],"nextPageCursor":""}}"#,
        ),
        json_ok(r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":""}}"#),
        json_ok(r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":""}}"#),
        json_ok(r#"{"retCode":0,"retMsg":"OK","result":{"list":[],"nextPageCursor":""}}"#),
        json_ok(r#"{"retCode":10016,"retMsg":"Server Error","result":{}}"#),
    ])?;
    let broker = build_broker(&server.origin)?;
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let linear_scope = bybit_scope(Product::Linear, Mode::Demo);

    assert!(matches!(
        rt.block_on(broker.bybit_funding_rate(&linear_scope, "BTC/USDT:USDT")),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "bybit_funding_rate_unsupported"
    ));

    let exp =
        rt.block_on(broker.bybit_other_account_exposure(&linear_scope, &clock, deadline()?))?;
    match exp {
        Observed::Known(out) => {
            assert_eq!(out.positions.len(), 2);
            assert_eq!(out.orders.len(), 1);
            assert_eq!(
                out.positions.first().map(|p| p.native_symbol.as_str()),
                Some("BTCPERP")
            );
            assert_eq!(
                out.positions.get(1).map(|p| p.native_symbol.as_str()),
                Some("BTCUSD")
            );
            assert_eq!(
                out.orders.first().map(|o| o.order_id.as_str()),
                Some("ord-usdc-1")
            );
        }
        Observed::Unknown { reason } => return Err(format!("unexpected unknown: {reason}").into()),
    }

    assert!(matches!(
        rt.block_on(broker.bybit_other_account_exposure(&linear_scope, &clock, deadline()?))?,
        Observed::Unknown { .. }
    ));

    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 7);
    assert!(reqs.iter().all(|r| r.sig_valid));
    assert_eq!(
        reqs.first().map(|r| r.raw_query.as_str()),
        Some("category=linear&settleCoin=USDC&limit=200")
    );
    assert_eq!(
        reqs.get(2).map(|r| r.raw_query.as_str()),
        Some("category=inverse&limit=200")
    );
    Ok(())
}

#[test]
fn order_status_history_fallback_and_validation() -> TestResult {
    let server = MockBybitServer::start(vec![
        json_ok(r#"{"retCode":0,"retMsg":"OK","result":{"list":[]}}"#),
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"o-1","orderLinkId":"q-link-1","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","orderStatus":"Filled","qty":"0.5","cumExecQty":"0.5","price":"60000","avgPrice":"60000","createdTime":"1700000000000"}]}}"#,
        ),
        json_ok(r#"{"retCode":10006,"retMsg":"Too many visits","result":{}}"#),
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"o-bad","orderLinkId":"q-bad","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","orderStatus":"PartiallyFilled","qty":"0.5","cumExecQty":"0.8","price":"60000"}]}}"#,
        ),
    ])?;
    let broker = build_broker(&server.origin)?;
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let spot_scope = bybit_scope(Product::Spot, Mode::Demo);

    let fallback = rt.block_on(broker.bybit_order_status(
        &spot_scope,
        &BybitOrderLookup::by_order_link_id("BTC/USDT", "q-link-1"),
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        fallback,
        Observed::Known(ref s) if s.order_id == "o-1" && s.state == BybitExchangeOrderState::Filled
    ));

    let rate_limited = rt.block_on(broker.bybit_order_status(
        &spot_scope,
        &BybitOrderLookup::by_order_link_id("BTC/USDT", "q-link-1"),
        &clock,
        deadline()?,
    ))?;
    assert!(
        matches!(rate_limited, Observed::Unknown { ref reason } if reason.contains("rate_limited"))
    );

    let over_cum = rt.block_on(broker.bybit_order_status(
        &spot_scope,
        &BybitOrderLookup::by_order_id("BTC/USDT", "o-bad"),
        &clock,
        deadline()?,
    ))?;
    assert!(
        matches!(over_cum, Observed::Unknown { ref reason } if reason == "bybit_order_cum_exec_exceeds_qty")
    );

    let both_ids = BybitOrderLookup {
        symbol: "BTC/USDT".to_owned(),
        order_id: Some("o-1".to_owned()),
        order_link_id: Some("q-1".to_owned()),
    };
    assert!(matches!(
        rt.block_on(broker.bybit_order_status(&spot_scope, &both_ids, &clock, deadline()?)),
        Err(ConnectorError::InvalidConfig { .. })
    ));

    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 4);
    assert!(reqs.iter().all(|r| r.sig_valid));
    assert_eq!(
        reqs.first().map(|r| r.path.as_str()),
        Some("/v5/order/realtime")
    );
    assert_eq!(
        reqs.get(1).map(|r| r.path.as_str()),
        Some("/v5/order/history")
    );
    Ok(())
}

#[test]
fn open_orders_pagination_and_http_error_classification() -> TestResult {
    let server = MockBybitServer::start(vec![
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"open-1","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","orderStatus":"New","qty":"1","cumExecQty":"0","price":"50000"}],"nextPageCursor":"p2"}}"#,
        ),
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"orderId":"open-2","symbol":"ETHUSDT","side":"Sell","orderType":"Limit","orderStatus":"New","qty":"2","cumExecQty":"0","price":"3000"}],"nextPageCursor":""}}"#,
        ),
        json_status(400, r#"{"retCode":10004,"retMsg":"error sign"}"#),
        MockReply::DropTcp,
    ])?;
    let broker = build_broker(&server.origin)?;
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let linear_scope = bybit_scope(Product::Linear, Mode::Demo);
    let spot_scope = bybit_scope(Product::Spot, Mode::Demo);

    let open = rt.block_on(broker.bybit_open_orders(&linear_scope, None, &clock, deadline()?))?;
    assert!(matches!(open, Observed::Known(ref rows) if rows.len() == 2));

    let bad_auth = rt.block_on(broker.balances(&spot_scope, &clock, deadline()?))?;
    assert!(
        matches!(bad_auth, Observed::Unknown { ref reason } if reason.contains("auth_rejected"))
    );

    let dropped = rt.block_on(broker.balances(&spot_scope, &clock, deadline()?))?;
    assert!(matches!(dropped, Observed::Unknown { .. }));

    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 4);
    assert!(reqs.iter().all(|r| r.sig_valid));
    assert_eq!(
        reqs.first().map(|r| r.raw_query.as_str()),
        Some("category=linear&settleCoin=USDT&limit=50")
    );
    Ok(())
}

#[test]
fn host_allowlist_and_usdt_linear_restriction_block_disallowed_requests_zero_http() -> TestResult {
    use qb_types::{Currency, Secret};
    use quantus_connector::{
        AssetClass, Broker, BrokerConfig, BybitConfig, BybitCredentials, BybitOrderClient,
        BybitOrderError, Instrument, Market,
    };

    let creds = || {
        BybitCredentials::new(
            Secret::new("synth-key".to_owned()),
            Secret::new("synth-secret".to_owned()),
        )
    };
    for bad in [
        "https://api.bybit.com",
        "https://api.bybit.com.",
        "https://api.bytick.com",
        "https://api-testnet.bybit.com",
        "https://203.0.113.10",
        "https://[2001:db8::1]:8443",
        "https://bybit.local.",
        "https://localhost.",
    ] {
        assert!(
            matches!(
                Broker::read_only(BrokerConfig::new().with_bybit(BybitConfig::new(bad, creds()))),
                Err(ConnectorError::InvalidConfig { ref reason }) if reason == "bybit_forbidden_origin_host"
            ),
            "expected read host rejection for {bad}"
        );
        assert!(
            matches!(
                BybitOrderClient::new(BybitConfig::new(bad, creds())),
                Err(BybitOrderError::InvalidConfig { ref reason }) if reason == "bybit_forbidden_origin_host"
            ),
            "expected write host rejection for {bad}"
        );
    }
    for ok in [
        "http://127.0.0.1:18080",
        "https://localhost:8443",
        "https://[::1]:8443",
        "https://bybit.mock.invalid",
        "https://sub.bybit.mock.invalid",
    ] {
        drop(Broker::read_only(
            BrokerConfig::new().with_bybit(BybitConfig::new(ok, creds())),
        )?);
        drop(BybitOrderClient::new(BybitConfig::new(ok, creds()))?);
    }

    let server = MockBybitServer::start(Vec::new())?;
    let broker = build_broker(&server.origin)?;
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let lin = bybit_scope(Product::Linear, Mode::Demo);
    for (sym, ccy) in [("BTC/USDC:USDC", "USDC"), ("ETH/BTC:BTC", "BTC")] {
        let inst = Instrument {
            asset_class: AssetClass::Crypto,
            product: Product::Linear,
            market: Market::Crypto,
            symbol: sym.to_owned(),
            exchange: "BYBIT".to_owned(),
            currency: Currency::new(ccy)?,
        };
        assert_eq!(
            rt.block_on(broker.quote(&lin, &inst, &clock, deadline()?))
                .err(),
            Some(ConnectorError::Unsupported {
                reason: "bybit_linear_usdt_only".to_owned()
            })
        );
        assert_eq!(
            rt.block_on(broker.bybit_positions(&lin, Some(sym), &clock, deadline()?))
                .err(),
            Some(ConnectorError::Unsupported {
                reason: "bybit_linear_usdt_only".to_owned()
            })
        );
    }
    assert!(server.finish()?.is_empty());
    Ok(())
}
