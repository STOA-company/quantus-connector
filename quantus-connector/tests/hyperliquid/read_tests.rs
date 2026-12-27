use qb_types::{Currency, Observed};
use quantus_connector::{
    AssetClass, Broker, BrokerConfig, ConnectorError, HlConfig, HlEnv, HlFeatureGate,
    HlOrderStatusState, Instrument, Market, McpPolicySnapshot, McpServer, Mode, OrderSide, Product,
    StaticMcpPolicy, Venue,
};
use serde_json::json;
use tokio::runtime::Builder;

use crate::{
    mock_server::{MockHlReply, MockHlServer},
    support::{
        dec, hl_scope, sample_meta_and_ctxs_fixture, test_clock, test_deadline, TestResult,
        TEST_BUILDER_ADDR, TEST_USER_ADDR,
    },
};

fn info_read_fixtures() -> Vec<MockHlReply> {
    vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::ok(json!({
            "marginSummary": {
                "accountValue": "10500.25", "totalNtlPos": "4762.5",
                "totalRawUsd": "5737.75", "totalMarginUsed": "476.25"
            },
            "withdrawable": "10024.0",
            "assetPositions": [{
                "type": "oneWay",
                "position": {
                    "coin": "BTC", "szi": "0.1", "entryPx": "47500.0",
                    "positionValue": "4762.5", "unrealizedPnl": "12.5",
                    "liquidationPx": "38000.0", "marginUsed": "476.25",
                    "leverage": { "type": "cross", "value": 10 }
                }
            }]
        })),
        MockHlReply::ok(json!([{
            "coin": "ETH", "limitPx": "2500.0", "oid": 9001, "side": "B",
            "sz": "0.25", "origSz": "0.25", "timestamp": 1_763_769_600_000_u64,
            "cloid": "0x00000000000000000000000000000001", "reduceOnly": false
        }])),
        MockHlReply::ok(json!({
            "coin": "BTC", "time": 1_763_769_600_000_u64,
            "levels": [
                [{ "px": "47624.5", "sz": "1.2", "n": 2 }],
                [{ "px": "47625.5", "sz": "1.5", "n": 3 }]
            ]
        })),
        MockHlReply::ok(json!([{
            "coin": "BTC", "px": "47625.5", "sz": "0.05", "side": "B",
            "time": 1_763_769_600_500_u64, "oid": 9002, "tid": 777_001,
            "fee": "0.083344", "feeToken": "USDC", "crossed": true,
            "closedPnl": "0", "hash": "0xabc123"
        }])),
        MockHlReply::ok(json!({
            "status": "order",
            "order": {
                "order": {
                    "coin": "BTC", "side": "B", "limitPx": "47625.5", "sz": "0",
                    "origSz": "0.05", "oid": 9002, "timestamp": 1_763_769_600_000_u64,
                    "cloid": "0x00000000000000000000000000000002"
                },
                "status": "filled", "statusTimestamp": 1_763_769_600_500_u64
            }
        })),
        MockHlReply::ok(json!(10)),
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::ok(json!({
            "marginSummary": {
                "accountValue": "10500.25", "totalNtlPos": "0",
                "totalRawUsd": "10500.25", "totalMarginUsed": "100.25"
            },
            "withdrawable": "10400.0", "assetPositions": []
        })),
    ]
}

#[test]
fn mock_hl_info_reads_and_unified_broker_quote_and_balance() -> TestResult {
    let server = MockHlServer::start(info_read_fixtures())?;
    let cfg = HlConfig::new(HlEnv::Testnet)
        .with_feature_gate(HlFeatureGate::read_only_enabled())
        .with_user_address(TEST_USER_ADDR)
        .with_base_url_override(&server.origin);
    let broker = Broker::read_only(BrokerConfig::new().with_hyperliquid(cfg))?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, scope, dl) = (test_clock()?, hl_scope(Mode::Demo), test_deadline()?);

    let Observed::Known(univ) = rt.block_on(broker.hl_meta_and_asset_ctxs(&scope, &clock, dl))?
    else {
        return Err("expected known universe".into());
    };
    assert_eq!(univ.entries.len(), 6);
    assert_eq!(univ.find_coin("BTC").map(|e| e.spec.sz_decimals), Some(5));

    let Observed::Known(state) =
        rt.block_on(broker.hl_clearinghouse_state(&scope, None, &clock, dl))?
    else {
        return Err("expected known clearinghouse state".into());
    };
    assert_eq!(state.margin_summary.account_value, dec("10500.25")?);
    assert_eq!(state.positions.first().map(|p| p.szi), Some(dec("0.1")?));

    let Observed::Known(orders) = rt.block_on(broker.hl_open_orders(&scope, None, dl))? else {
        return Err("expected known open orders".into());
    };
    assert_eq!(orders.first().map(|o| o.side), Some(OrderSide::Buy));

    let Observed::Known(l2) = rt.block_on(broker.hl_l2_book(&scope, "BTCUSDT", &clock, dl))? else {
        return Err("expected known l2 book".into());
    };
    assert_eq!(l2.mid_price(), Some(dec("47625")?));

    let Observed::Known(fills) = rt.block_on(broker.hl_user_fills(&scope, None, dl))? else {
        return Err("expected known fills".into());
    };
    assert_eq!(fills.first().map(|f| f.tid), Some(777_001));

    let Observed::Known(st) =
        rt.block_on(broker.hl_order_status_by_oid(&scope, None, 9002, &clock, dl))?
    else {
        return Err("expected known order status".into());
    };
    assert_eq!(st.state, HlOrderStatusState::Filled);
    assert_eq!(
        rt.block_on(broker.hl_max_builder_fee(&scope, None, TEST_BUILDER_ADDR, dl))?,
        Observed::Known(10)
    );

    let inst = Instrument {
        asset_class: AssetClass::Crypto,
        product: Product::Linear,
        market: Market::Crypto,
        symbol: "BTC".to_owned(),
        exchange: "HYPERLIQUID".to_owned(),
        currency: Currency::new("USDC")?,
    };
    let Observed::Known(q) = rt.block_on(broker.quote(&scope, &inst, &clock, dl))? else {
        return Err("expected known quote".into());
    };
    assert_eq!(q.provider, Venue::Hyperliquid);
    assert_eq!(q.price.amount(), "47625");

    let Observed::Known(b) = rt.block_on(broker.balances(&scope, &clock, dl))? else {
        return Err("expected known balances".into());
    };
    assert_eq!(
        b.entries.first().map(|e| e.free.amount()),
        Some("10400".to_owned())
    );

    let seen = server.finish()?;
    assert_eq!(seen.len(), 9);
    assert!(seen.iter().all(|req| req.path == "/info"));
    Ok(())
}

#[test]
fn disabled_hl_adapter_rejects_reads_without_network_and_mcp_reports_unconfigured() -> TestResult {
    let server = MockHlServer::start(vec![])?;
    let disabled_cfg = HlConfig::new(HlEnv::Testnet)
        .with_user_address(TEST_USER_ADDR)
        .with_base_url_override(&server.origin);
    let broker = Broker::read_only(BrokerConfig::new().with_hyperliquid(disabled_cfg))?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, scope, dl) = (test_clock()?, hl_scope(Mode::Demo), test_deadline()?);

    let err = rt.block_on(broker.hl_meta_and_asset_ctxs(&scope, &clock, dl));
    assert!(matches!(err, Err(ConnectorError::Unsupported { .. })));

    let policy = StaticMcpPolicy::new(McpPolicySnapshot {
        allowed_venues: vec![Venue::Hyperliquid],
        allowed_account_refs: vec!["acct-hl-01".to_owned()],
        revoked: false,
        expires_at: None,
        policy_generation: 1,
    });
    let mcp = McpServer::new(broker, policy);
    let req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "get_capabilities", "arguments": { "venue": "hyperliquid" } }
    })
    .to_string();
    let resp_raw = rt
        .block_on(mcp.handle_jsonrpc_line(&req, &clock, dl))
        .ok_or("missing mcp reply")?;
    let resp: serde_json::Value = serde_json::from_str(&resp_raw)?;
    assert_eq!(
        resp.pointer("/result/structuredContent/venues/0/configured")
            .and_then(serde_json::Value::as_bool),
        Some(false)
    );
    assert!(server.finish()?.is_empty());
    Ok(())
}

pub(crate) fn read_broker(origin: &str, user: bool) -> TestResult<Broker> {
    let mut cfg = HlConfig::new(HlEnv::Testnet)
        .with_feature_gate(HlFeatureGate::read_only_enabled())
        .with_base_url_override(origin);
    if user {
        cfg = cfg.with_user_address(TEST_USER_ADDR);
    }
    Ok(Broker::read_only(
        BrokerConfig::new().with_hyperliquid(cfg),
    )?)
}

pub(crate) fn btc_instrument() -> TestResult<Instrument> {
    Ok(Instrument {
        asset_class: AssetClass::Crypto,
        product: Product::Linear,
        market: Market::Crypto,
        symbol: "BTC".to_owned(),
        exchange: "HYPERLIQUID".to_owned(),
        currency: Currency::new("USDC")?,
    })
}

#[test]
fn non_allowlisted_hosts_are_rejected_at_construction_without_network() -> TestResult {
    for origin in [
        "https://evil.example.com",
        "https://api.hyperliquid.xyz.evil.example.com",
        "https://api.hyperliquid-testnet.xyz:8443",
        "http://api.hyperliquid-testnet.xyz",
        "https://user:@api.hyperliquid-testnet.xyz",
        "https://api.hyperliquid.xyz", // mainnet host on a testnet adapter
        "https://203.0.113.5",
    ] {
        let cfg = HlConfig::new(HlEnv::Testnet)
            .with_feature_gate(HlFeatureGate::read_only_enabled())
            .with_approved_external_read_hosts(true)
            .with_base_url_override(origin);
        assert!(
            Broker::read_only(BrokerConfig::new().with_hyperliquid(cfg)).is_err(),
            "expected {origin} to be rejected"
        );
    }
    // Even the official host needs the explicit external-host approval flag.
    let unapproved = HlConfig::new(HlEnv::Testnet)
        .with_feature_gate(HlFeatureGate::read_only_enabled())
        .with_base_url_override("https://api.hyperliquid-testnet.xyz");
    assert!(Broker::read_only(BrokerConfig::new().with_hyperliquid(unapproved)).is_err());
    let no_override = HlConfig::new(HlEnv::Testnet).with_adapter_enabled(true);
    assert!(Broker::read_only(BrokerConfig::new().with_hyperliquid(no_override)).is_err());
    Ok(())
}

#[test]
fn malformed_sz_decimals_and_duplicate_coins_fail_catalog_closed() -> TestResult {
    let cases = [
        ("sz_decimals_above_max", json!(7)),
        ("sz_decimals_negative", json!(-1)),
        ("sz_decimals_string", json!("5")),
        (
            "sz_decimals_fraction",
            serde_json::from_str::<serde_json::Value>("2.5")?,
        ),
    ];
    let rt = Builder::new_current_thread().enable_all().build()?;
    for (label, bad) in cases {
        let mut body = sample_meta_and_ctxs_fixture();
        if let Some(entry) = body.pointer_mut("/0/universe/1") {
            entry["szDecimals"] = bad;
        }
        let server = MockHlServer::start(vec![MockHlReply::ok(body)])?;
        let broker = read_broker(&server.origin, true)?;
        let res = rt.block_on(broker.hl_fetch_perp_catalog(
            &hl_scope(Mode::Demo),
            &test_clock()?,
            test_deadline()?,
        ))?;
        assert!(
            matches!(res, Observed::Unknown { .. }),
            "{label}: expected Unknown, got {res:?}"
        );
        assert_eq!(server.finish()?.len(), 1);
    }

    let mut dup = sample_meta_and_ctxs_fixture();
    if let Some(entry) = dup.pointer_mut("/0/universe/1") {
        entry["name"] = json!("BTC");
    }
    let server = MockHlServer::start(vec![MockHlReply::ok(dup)])?;
    let broker = read_broker(&server.origin, true)?;
    let res = rt.block_on(broker.hl_fetch_perp_catalog(
        &hl_scope(Mode::Demo),
        &test_clock()?,
        test_deadline()?,
    ))?;
    assert!(
        matches!(res, Observed::Unknown { .. }),
        "duplicate coin: {res:?}"
    );
    server.finish()?;
    Ok(())
}

#[test]
fn invalid_market_values_and_wrong_coin_fail_closed_and_mcp_lists_read_ops_only() -> TestResult {
    let bad_meta = json!([
        { "universe": [{ "name": "BTC", "szDecimals": 5, "maxLeverage": 40, "onlyIsolated": false }] },
        [{ "markPx": "47625", "midPx": "-1", "oraclePx": "47625", "funding": "-0.0001", "openInterest": "100", "dayNtlVlm": "1000" }]
    ]);
    let wrong_coin = json!({
        "coin": "ETH", "time": 1_763_769_600_000_u64,
        "levels": [[{ "px": "2500", "sz": "1", "n": 1 }], [{ "px": "2501", "sz": "1", "n": 1 }]]
    });
    let server = MockHlServer::start(vec![MockHlReply::ok(bad_meta), MockHlReply::ok(wrong_coin)])?;
    let broker = read_broker(&server.origin, true)?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, scope, dl) = (test_clock()?, hl_scope(Mode::Demo), test_deadline()?);
    assert!(matches!(
        rt.block_on(broker.quote(&scope, &btc_instrument()?, &clock, dl))?,
        Observed::Unknown { .. }
    ));
    assert!(matches!(
        rt.block_on(broker.hl_l2_book(&scope, "BTC", &clock, dl))?,
        Observed::Unknown { .. }
    ));

    let mcp = McpServer::new(
        broker,
        StaticMcpPolicy::new(McpPolicySnapshot {
            allowed_venues: vec![Venue::Hyperliquid],
            allowed_account_refs: vec!["acct-hl-01".to_owned()],
            revoked: false,
            expires_at: None,
            policy_generation: 1,
        }),
    );
    let req = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": "get_capabilities", "arguments": { "venue": "hyperliquid" } }
    })
    .to_string();
    let resp: serde_json::Value = serde_json::from_str(
        &rt.block_on(mcp.handle_jsonrpc_line(&req, &clock, dl))
            .ok_or("missing mcp reply")?,
    )?;
    let sup = resp
        .pointer("/result/structuredContent/venues/0/capabilities/0/supported_operations")
        .and_then(|v| v.as_array())
        .ok_or("missing supported_operations")?;
    let names: Vec<&str> = sup.iter().filter_map(|v| v.as_str()).collect();
    assert_eq!(names, vec!["get_quote", "get_balance"]);
    assert_eq!(server.finish()?.len(), 2);
    Ok(())
}

#[test]
fn read_only_session_never_calls_a_non_info_path() -> TestResult {
    let server = MockHlServer::start(vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::ok(json!({
            "coin": "BTC", "time": 1_763_769_600_000_u64,
            "levels": [[{ "px": "47624.5", "sz": "1.2", "n": 2 }], [{ "px": "47625.5", "sz": "1.5", "n": 3 }]]
        })),
    ])?;
    let broker = read_broker(&server.origin, true)?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, scope, dl) = (test_clock()?, hl_scope(Mode::Demo), test_deadline()?);
    drop(rt.block_on(broker.hl_fetch_perp_catalog(&scope, &clock, dl))?);
    drop(rt.block_on(broker.hl_l2_book(&scope, "BTC", &clock, dl))?);
    let seen = server.finish()?;
    assert_eq!(seen.len(), 2);
    assert!(seen.iter().all(|r| r.path == "/info"));
    Ok(())
}

#[test]
fn rate_limited_http_429_maps_to_observed_unknown() -> TestResult {
    let server = MockHlServer::start(vec![MockHlReply::status(429, "{\"error\":\"rate limit\"}")])?;
    let cfg = HlConfig::new(HlEnv::Testnet)
        .with_feature_gate(HlFeatureGate::read_only_enabled())
        .with_base_url_override(&server.origin);
    let broker = Broker::read_only(BrokerConfig::new().with_hyperliquid(cfg))?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let res = rt.block_on(broker.hl_meta_and_asset_ctxs(
        &hl_scope(Mode::Demo),
        &test_clock()?,
        test_deadline()?,
    ))?;
    assert!(matches!(res, Observed::Unknown { ref reason } if reason.contains("hl_rate_limited")));
    assert_eq!(server.finish()?.len(), 1);
    Ok(())
}
