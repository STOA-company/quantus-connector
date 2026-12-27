//! Exposure and margin-mode evidence read through the adapter from `/info`.
use qb_types::Observed;
use quantus_connector::{
    Broker, BrokerConfig, HlConfig, HlEnv, HlExposureEvidence, HlFeatureGate, HlMarginMode,
    HlMarginModeEvidence, HlReduceOnlyOpenSz, Mode,
};
use serde_json::{json, Value};
use tokio::runtime::Builder;

use crate::{
    mock_server::{MockHlReply, MockHlServer},
    support::{
        dec, hl_account, hl_scope, test_clock, test_deadline, TestResult, NOW_MS, TEST_USER_ADDR,
        TEST_VAULT_ADDR,
    },
};

fn clearinghouse() -> Value {
    json!({
        "marginSummary": {
            "accountValue": "1000", "totalNtlPos": "700", "totalRawUsd": "300",
            "totalMarginUsed": "700"
        },
        "withdrawable": "300",
        "assetPositions": [
            { "position": { "coin": "BTC", "szi": "-0.01", "positionValue": "500",
                "unrealizedPnl": "0", "leverage": { "type": "isolated", "value": 1 } } },
            { "position": { "coin": "ETH", "szi": "0.1", "positionValue": "200",
                "unrealizedPnl": "0", "leverage": { "type": "cross", "value": 3 } } }
        ],
        "time": NOW_MS - 40
    })
}

fn open_orders() -> Value {
    json!([
        { "coin": "BTC", "side": "B", "limitPx": "50000", "sz": "0.02", "oid": 5, "timestamp": NOW_MS },
        { "coin": "ETH", "side": "A", "limitPx": "2000", "sz": "0.05", "oid": 6, "timestamp": NOW_MS },
        { "coin": "ETH", "side": "A", "limitPx": "2000", "sz": "0.1", "oid": 7, "timestamp": NOW_MS, "reduceOnly": true }
    ])
}

/// Runs both evidence reads of the vault account against the given replies.
fn read<T>(
    replies: Vec<Value>,
    call: impl FnOnce(&tokio::runtime::Runtime, &Broker) -> TestResult<Observed<T>>,
) -> TestResult<(Observed<T>, Vec<Value>)> {
    let server = MockHlServer::start(replies.into_iter().map(MockHlReply::ok).collect())?;
    let broker = Broker::read_only(
        BrokerConfig::new().with_hyperliquid(
            HlConfig::new(HlEnv::Testnet)
                .with_feature_gate(HlFeatureGate::read_only_enabled())
                .with_user_address(TEST_USER_ADDR)
                .with_base_url_override(&server.origin),
        ),
    )?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let out = call(&rt, &broker)?;
    let bodies = server.finish()?.into_iter().map(|r| r.body).collect();
    Ok((out, bodies))
}

fn exposure(replies: Vec<Value>) -> TestResult<(Observed<HlExposureEvidence>, Vec<Value>)> {
    let acct = hl_account(HlEnv::Testnet, Some(TEST_VAULT_ADDR))?;
    read(replies, |rt, broker| {
        Ok(rt.block_on(broker.hl_fetch_exposure_evidence(
            &hl_scope(Mode::Demo),
            &acct,
            "BTC",
            &test_clock()?,
            test_deadline()?,
        ))?)
    })
}

fn margin(reply: Value) -> TestResult<(Observed<HlMarginModeEvidence>, Vec<Value>)> {
    let acct = hl_account(HlEnv::Testnet, Some(TEST_VAULT_ADDR))?;
    read(vec![reply], |rt, broker| {
        Ok(rt.block_on(broker.hl_fetch_margin_mode_evidence(
            &hl_scope(Mode::Demo),
            &acct,
            "BTC",
            &test_clock()?,
            test_deadline()?,
        ))?)
    })
}

#[test]
fn exposure_reads_orders_before_positions_and_never_nets_open_orders() -> TestResult {
    let (out, bodies) = exposure(vec![open_orders(), clearinghouse()])?;
    let Observed::Known(ev) = out else {
        return Err(format!("expected evidence, got {out:?}").into());
    };
    let kinds: Vec<_> = bodies.iter().filter_map(|b| b["type"].as_str()).collect();
    assert_eq!(kinds, ["openOrders", "clearinghouseState"]);
    assert!(bodies.iter().all(|b| b["user"] == TEST_VAULT_ADDR));
    assert_eq!(ev.trading_user_address, TEST_VAULT_ADDR);
    assert_eq!(ev.coin, "BTC");
    assert_eq!(ev.equity_usd, dec("1000")?);
    assert_eq!(ev.current_gross_notional_usd, dec("700")?);
    assert_eq!(ev.current_coin_position_sz, dec("-0.01")?);
    // 0.02 BTC although it would only flip the short, plus 0.05 ETH. The reduce-only row adds no
    // notional and is kept as a quantity instead.
    assert_eq!(ev.open_orders_notional_usd, dec("1100")?);
    let exits: Vec<_> = ev.reduce_only_open_sz.iter().collect();
    let eth = HlReduceOnlyOpenSz {
        buy: dec("0")?,
        sell: dec("0.1")?,
    };
    assert_eq!(exits, [(&"ETH".to_owned(), &eth)]);
    assert_eq!(ev.exchange_time_ms, NOW_MS - 40);
    Ok(())
}

#[test]
fn exposure_without_exchange_time_or_with_ambiguous_positions_is_unknown() -> TestResult {
    let mut no_time = clearinghouse();
    no_time.as_object_mut().ok_or("object")?.remove("time");
    let mut duplicate = clearinghouse();
    *duplicate
        .pointer_mut("/assetPositions/1/position/coin")
        .ok_or("coin")? = json!("BTC");
    let mut no_mode = clearinghouse();
    *no_mode
        .pointer_mut("/assetPositions/0/position/leverage")
        .ok_or("leverage")? = json!({ "value": 1 });
    for state in [no_time, duplicate, no_mode] {
        let (out, _) = exposure(vec![open_orders(), state])?;
        assert!(matches!(out, Observed::Unknown { .. }), "{out:?}");
    }
    Ok(())
}

#[test]
fn margin_mode_is_known_only_when_stated_for_this_wallet_and_coin() -> TestResult {
    let reply = |user: &str, coin: &str, leverage: Value| json!({ "user": user, "coin": coin, "leverage": leverage, "markPx": "50000" });
    for (wire, mode) in [
        ("isolated", HlMarginMode::Isolated),
        ("cross", HlMarginMode::Cross),
    ] {
        let (out, bodies) = margin(reply(
            TEST_VAULT_ADDR,
            "BTC",
            json!({ "type": wire, "value": 3 }),
        ))?;
        let Observed::Known(ev) = out else {
            return Err(format!("expected evidence, got {out:?}").into());
        };
        assert_eq!((ev.mode, ev.leverage), (mode, 3));
        assert_eq!(
            bodies,
            [json!({ "type": "activeAssetData", "user": TEST_VAULT_ADDR, "coin": "BTC" })]
        );
    }
    let isolated = json!({ "type": "isolated", "value": 3 });
    for bad in [
        reply(TEST_USER_ADDR, "BTC", isolated.clone()),
        reply(TEST_VAULT_ADDR, "ETH", isolated.clone()),
        reply(TEST_VAULT_ADDR, "BTC", json!({ "value": 3 })),
        reply(
            TEST_VAULT_ADDR,
            "BTC",
            json!({ "type": "portfolio", "value": 3 }),
        ),
        reply(
            TEST_VAULT_ADDR,
            "BTC",
            json!({ "type": "isolated", "value": 0 }),
        ),
        reply(TEST_VAULT_ADDR, "BTC", json!({ "type": "isolated" })),
        json!({ "coin": "BTC", "leverage": isolated }),
        Value::Null,
    ] {
        let (out, _) = margin(bad.clone())?;
        assert!(matches!(out, Observed::Unknown { .. }), "{bad}: {out:?}");
    }
    Ok(())
}
