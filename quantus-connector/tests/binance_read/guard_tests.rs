use qb_types::Observed;
use quantus_connector::{
    binance_validate_mock_origin, BinanceConfig, BinanceEnv, BinanceMyTradesQuery,
    BinanceOrderLookup, Broker, BrokerConfig, ConnectorError, Mode, Product,
};

use crate::server::{
    build_broker, clock, creds, crypto_instrument, deadline, json_ok, json_status, runtime, scope,
    MockBinanceReadServer, MockReply, TestResult, TEST_KEY, TEST_SECRET,
};

#[test]
fn binance_prod_env_and_live_hosts_blocked_at_construction_and_mock_allowlist_works() -> TestResult
{
    let prod_cfg = BinanceConfig::new(creds())
        .with_env(BinanceEnv::Prod)
        .with_spot_base_url("http://127.0.0.1:9999");
    let prod_res = Broker::read_only(BrokerConfig::new().with_binance(prod_cfg));
    assert!(matches!(prod_res, Err(ConnectorError::Unsupported { .. })));

    for live_url in [
        "https://api.binance.com",
        "https://fapi.binance.com",
        "https://demo-fapi.binance.com",
        "https://api.binance.us",
        "https://testnet.binance.vision",
        "https://api1.binance.com:443",
    ] {
        let spot_res = Broker::read_only(
            BrokerConfig::new()
                .with_binance(BinanceConfig::new(creds()).with_spot_base_url(live_url)),
        );
        assert!(matches!(spot_res, Err(ConnectorError::Unsupported { .. })));

        let lin_res = Broker::read_only(
            BrokerConfig::new()
                .with_binance(BinanceConfig::new(creds()).with_linear_base_url(live_url)),
        );
        assert!(matches!(lin_res, Err(ConnectorError::Unsupported { .. })));
    }

    for unknown_url in ["https://evil.example.com", "https://203.0.113.1:8080"] {
        let res = Broker::read_only(
            BrokerConfig::new()
                .with_binance(BinanceConfig::new(creds()).with_spot_base_url(unknown_url)),
        );
        assert!(matches!(res, Err(ConnectorError::InvalidConfig { .. })));
    }

    for allowed in [
        "http://127.0.0.1:8080",
        "http://localhost:8080",
        "http://[::1]:8080",
        "https://spot.mock.invalid",
        "https://fapi.mock.invalid:8443",
    ] {
        binance_validate_mock_origin(allowed)?;
        let broker = Broker::read_only(
            BrokerConfig::new()
                .with_binance(BinanceConfig::new(creds()).with_spot_base_url(allowed)),
        )?;
        let dbg = format!("{broker:?}");
        assert!(!dbg.contains(TEST_KEY) && !dbg.contains(TEST_SECRET));
    }
    Ok(())
}

#[test]
fn binance_mode_live_blocked_across_all_read_methods_with_zero_http() -> TestResult {
    let (clk, _) = clock()?;
    let srv = MockBinanceReadServer::start(Vec::new())?;
    let broker = build_broker(Some(&srv.origin), Some(&srv.origin))?;
    let rt = runtime()?;
    let live_spot = scope(Product::Spot, Mode::Live);
    let live_lin = scope(Product::Linear, Mode::Live);
    let inst = crypto_instrument(Product::Spot, "BTC/USDT", "USDT")?;

    assert!(matches!(
        rt.block_on(broker.balances(&live_spot, &clk, deadline()?)),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(matches!(
        rt.block_on(broker.quote(&live_spot, &inst, &clk, deadline()?)),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(matches!(
        rt.block_on(broker.binance_order_book(&live_spot, "BTC/USDT", None, &clk, deadline()?)),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(matches!(
        rt.block_on(broker.binance_exchange_rules(&live_spot, None, &clk, deadline()?)),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(matches!(
        rt.block_on(broker.binance_positions(&live_lin, None, &clk, deadline()?)),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(matches!(
        rt.block_on(broker.binance_funding_rate(&live_lin, "BTC/USDT:USDT", &clk, deadline()?)),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(matches!(
        rt.block_on(broker.binance_open_orders(&live_lin, None, &clk, deadline()?)),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(matches!(
        rt.block_on(broker.binance_order_status(
            &live_lin,
            &BinanceOrderLookup::by_order_id("BTC/USDT:USDT", "1"),
            &clk,
            deadline()?,
        )),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(matches!(
        rt.block_on(broker.binance_my_trades(
            &live_lin,
            &BinanceMyTradesQuery::new("BTC/USDT:USDT"),
            &clk,
            deadline()?,
        )),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(matches!(
        rt.block_on(broker.binance_open_algo_orders(&live_lin, "BTC/USDT:USDT", &clk, deadline()?)),
        Err(ConnectorError::Unsupported { .. })
    ));

    assert!(srv.finish()?.is_empty());
    Ok(())
}

#[test]
fn binance_rejects_duplicate_json_keys_at_nested_depth_and_honors_custom_recv_window() -> TestResult
{
    let (clk, _) = clock()?;
    let srv = MockBinanceReadServer::start(vec![
        json_ok(r#"{"balances":[{"asset":"USDT","free":"10","free":"999","locked":"0"}]}"#),
        json_ok(
            r#"{"symbol":"BTCUSDT","lastPrice":"90000","lastPrice":"1","closeTime":1763769600000}"#,
        ),
    ])?;
    let cfg = BinanceConfig::new(creds())
        .with_spot_base_url(srv.origin.clone())
        .with_recv_window_ms(10_000)
        .with_max_pages(10);
    let broker = Broker::read_only(BrokerConfig::new().with_binance(cfg))?;
    let rt = runtime()?;

    let dup_bal =
        rt.block_on(broker.balances(&scope(Product::Spot, Mode::Paper), &clk, deadline()?))?;
    assert!(matches!(
        dup_bal,
        Observed::Unknown { ref reason } if reason == "binance_duplicate_json_key"
    ));

    let inst = crypto_instrument(Product::Spot, "BTC/USDT", "USDT")?;
    let dup_q =
        rt.block_on(broker.quote(&scope(Product::Spot, Mode::Paper), &inst, &clk, deadline()?))?;
    assert!(matches!(
        dup_q,
        Observed::Unknown { ref reason } if reason == "binance_duplicate_json_key"
    ));

    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs.first().map(|r| r.method.as_str()), Some("GET"));
    assert_eq!(
        reqs.first().and_then(|r| r.param("recvWindow")),
        Some("10000")
    );
    assert!(reqs.first().is_some_and(|r| r.sig_valid));

    let bad_rw = Broker::read_only(
        BrokerConfig::new().with_binance(
            BinanceConfig::new(creds())
                .with_spot_base_url("http://127.0.0.1:8080")
                .with_recv_window_ms(60_001),
        ),
    );
    assert!(matches!(bad_rw, Err(ConnectorError::InvalidConfig { .. })));
    Ok(())
}

#[test]
fn binance_read_returns_unknown_on_429_rate_limit_and_tcp_drop_without_retry() -> TestResult {
    let (clk, _) = clock()?;
    let srv = MockBinanceReadServer::start(vec![
        json_status(429, r#"{"code":-1003,"msg":"too many requests"}"#),
        MockReply::DropTcp,
    ])?;
    let broker = build_broker(Some(&srv.origin), None)?;
    let rt = runtime()?;
    let sp = scope(Product::Spot, Mode::Paper);

    let rl = rt.block_on(broker.balances(&sp, &clk, deadline()?))?;
    assert!(matches!(rl, Observed::Unknown { .. }));

    let dropped = rt.block_on(broker.balances(&sp, &clk, deadline()?))?;
    assert!(matches!(dropped, Observed::Unknown { .. }));

    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 2);
    assert!(reqs.iter().all(|r| r.method == "GET"));
    Ok(())
}
