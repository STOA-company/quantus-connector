use qb_types::{Currency, Observed, Secret};
use quantus_connector::{
    AssetClass, AvailableBalanceSemantics, Broker, BrokerConfig, ConnectorError, GrvtConfig,
    GrvtEndpointOverrides, GrvtEnv, GrvtMarginMode, GrvtOrderLookup, GrvtOrderStatus,
    GrvtPositionSide, GrvtReconcileTarget, Instrument, Market, Product,
};
use serde_json::json;

use crate::{
    server::{MockGrvtServer, ServerReply},
    support::{
        clock, deadline, demo_scope, live_scope, read_broker, runtime, sample_intent,
        ReconcileLedger, TestResult, FIXED_UNIX_SECS, SUB_ACCOUNT_ID, SYNTH_API_KEY,
    },
};

fn btc_instrument() -> Result<Instrument, Box<dyn std::error::Error>> {
    Ok(Instrument {
        asset_class: AssetClass::Crypto,
        product: Product::Linear,
        market: Market::Crypto,
        symbol: "BTC_USDT_Perp".to_owned(),
        exchange: "GRVT".to_owned(),
        currency: Currency::new("USDT")?,
    })
}

#[test]
fn quote_uses_exact_event_time_and_unknown_when_missing_or_zero() -> TestResult {
    let event_secs = FIXED_UNIX_SECS - 42;
    let event_ns = format!("{event_secs}123000000");
    let server = MockGrvtServer::start(vec![
        ServerReply::json(
            200,
            json!({"result": {"instrument": "BTC_USDT_Perp", "last_price": "68900.5", "event_time": event_ns}})
                .to_string(),
        ),
        ServerReply::json(
            200,
            json!({"result": {"instrument": "BTC_USDT_Perp", "last_price": "68900.5"}}).to_string(),
        ),
        ServerReply::json(
            200,
            json!({"result": {"instrument": "BTC_USDT_Perp", "last_price": "68900.5", "event_time": "0"}})
                .to_string(),
        ),
        ServerReply::json(
            200,
            json!({"result": {"instrument": "BTC_USDT_Perp", "last_price": "68900.5", "event_time": "bad"}})
                .to_string(),
        ),
    ])?;
    let broker = read_broker(&server.origin, 10)?;
    let rt = runtime()?;
    let clk = clock()?;
    let scope = demo_scope();
    let inst = btc_instrument()?;

    let first = rt.block_on(broker.quote(&scope, &inst, &clk, deadline()?))?;
    let Observed::Known(q) = first else {
        return Err("expected Known quote".into());
    };
    assert_eq!(q.symbol, "BTC_USDT_Perp");
    assert_eq!(q.price.amount(), "68900.5");
    assert_eq!(q.observed_at.utc().unix_timestamp(), event_secs);
    assert_eq!(q.observed_at.utc().nanosecond(), 123_000_000);

    for _ in 0..3 {
        let obs = rt.block_on(broker.quote(&scope, &inst, &clk, deadline()?))?;
        assert!(matches!(obs, Observed::Unknown { .. }));
    }
    assert_eq!(server.finish()?.len(), 4);
    Ok(())
}

#[test]
fn balances_and_perp_state_prefer_results_and_fallback_to_result() -> TestResult {
    let server = MockGrvtServer::start(vec![
        ServerReply::login_ok(),
        ServerReply::json(
            200,
            json!({
                "result": {
                    "sub_account_id": SUB_ACCOUNT_ID,
                    "spot_balances": [
                        {"currency": "USDT", "balance": "1500.25", "available_to_transfer": "1200.10"}
                    ]
                }
            })
            .to_string(),
        ),
        ServerReply::json(
            200,
            json!({"results": [{"instrument": "BTC_USDT_Perp", "leverage": "5", "max_leverage": "20", "margin_type": "ISOLATED"}]})
                .to_string(),
        ),
        ServerReply::json(
            200,
            json!({"result": [{"instrument": "BTC_USDT_Perp", "size": "0.25", "margin_type": "ISOLATED", "entry_price": "68000", "est_liquidation_price": "55000"}]})
                .to_string(),
        ),
        ServerReply::json(
            200,
            json!({"result": [{"order_id": "oid-101", "legs": [{"instrument": "BTC_USDT_Perp"}]}]})
                .to_string(),
        ),
        ServerReply::json(
            200,
            json!({"result": [{"instrument": "BTC_USDT_Perp", "leverage": "3", "margin_type": "CROSS"}]})
                .to_string(),
        ),
        ServerReply::json(200, json!({"result": []}).to_string()),
        ServerReply::json(200, json!({"result": []}).to_string()),
    ])?;
    let broker = read_broker(&server.origin, 10)?;
    let rt = runtime()?;
    let clk = clock()?;
    let scope = demo_scope();

    let bal = rt.block_on(broker.balances(&scope, &clk, deadline()?))?;
    let Observed::Known(snap) = bal else {
        return Err("expected Known balances".into());
    };
    assert_eq!(
        snap.available_semantics,
        AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed
    );
    let entry = snap.entries.first().ok_or("missing balance entry")?;
    assert_eq!(entry.free.amount(), "1200.1");
    assert_eq!(entry.locked.amount(), "300.15");

    let state1 = rt.block_on(broker.grvt_perp_state(&scope, "BTC-USDT", &clk, deadline()?))?;
    let Observed::Known(ps1) = state1 else {
        return Err("expected Known perp state 1".into());
    };
    assert_eq!(ps1.leverage, 5);
    assert_eq!(ps1.margin_mode, GrvtMarginMode::Isolated);
    assert_eq!(ps1.pending_order_ids, vec!["oid-101".to_owned()]);
    let pos = ps1.position.ok_or("expected open position")?;
    assert_eq!(pos.side, GrvtPositionSide::Long);
    assert_eq!(pos.size.value(), "0.25");

    let state2 = rt.block_on(broker.grvt_perp_state(&scope, "BTC_USDT_Perp", &clk, deadline()?))?;
    let Observed::Known(ps2) = state2 else {
        return Err("expected Known perp state 2".into());
    };
    assert_eq!(ps2.leverage, 3);
    assert_eq!(ps2.margin_mode, GrvtMarginMode::Cross);
    assert!(ps2.position.is_none());
    let seen = server.finish()?;
    assert_eq!(seen.len(), 8);
    assert_eq!(
        seen.first().map(|r| r.path.as_str()),
        Some("/auth/api_key/login")
    );
    assert_eq!(
        seen.first().and_then(|r| r.header("cookie")),
        Some("rm=true;")
    );
    Ok(())
}

fn malformed_read_replies() -> Vec<ServerReply> {
    vec![
        ServerReply::login_ok(),
        ServerReply::json(
            200,
            json!({"results": [{"instrument": "BTC_USDT_Perp", "leverage": "3.5", "margin_type": "ISOLATED"}]})
                .to_string(),
        ),
        ServerReply::json(
            200,
            json!({"results": [{"instrument": "BTC_USDT_Perp", "leverage": "5", "margin_type": "ISOLATED"}]})
                .to_string(),
        ),
        ServerReply::json(
            200,
            json!({"result": [
                {"instrument": "BTC_USDT_Perp", "size": "0.1", "margin_type": "ISOLATED"},
                {"instrument": "BTC_USDT_Perp", "size": "0.2", "margin_type": "ISOLATED"}
            ]})
            .to_string(),
        ),
        ServerReply::json(
            200,
            json!({"result": {
                "order_id": "oid-wrong",
                "metadata": {"client_order_id": "12849124598342353211"},
                "legs": [{"instrument": "BTC_USDT_Perp", "size": "1", "is_buying_asset": true}],
                "state": {"status": "OPEN", "traded_size": ["0"]}
            }})
            .to_string(),
        ),
        ServerReply::json(
            200,
            json!({"result": {
                "order_id": "oid-1",
                "metadata": {"client_order_id": "12849124598342353211"},
                "legs": [{"instrument": "BTC_USDT_Perp", "size": "1", "is_buying_asset": true}],
                "state": {"status": "OPEN", "traded_size": ["1.5"]}
            }})
            .to_string(),
        ),
        ServerReply::json(
            200,
            json!({"result": [{
                "order_id": "oid-ok",
                "metadata": {"client_order_id": "12849124598342353211"},
                "legs": [{"instrument": "BTC_USDT_Perp", "size": "1", "is_buying_asset": true}],
                "state": {"status": "OPEN", "traded_size": ["0.25"]}
            }]})
            .to_string(),
        ),
    ]
}

#[test]
fn perp_state_and_order_reads_fail_closed_on_malformed_or_mismatched_rows() -> TestResult {
    let server = MockGrvtServer::start(malformed_read_replies())?;
    let broker = read_broker(&server.origin, 10)?;
    let rt = runtime()?;
    let clk = clock()?;
    let scope = demo_scope();

    assert!(matches!(
        rt.block_on(broker.grvt_perp_state(&scope, "BTC_USDT_Perp", &clk, deadline()?))?,
        Observed::Unknown { .. }
    ));
    assert!(matches!(
        rt.block_on(broker.grvt_perp_state(&scope, "BTC_USDT_Perp", &clk, deadline()?))?,
        Observed::Unknown { .. }
    ));
    assert!(matches!(
        rt.block_on(broker.grvt_order_status(
            &scope,
            &GrvtOrderLookup::by_order_id("BTC_USDT_Perp", "oid-expected"),
            &clk,
            deadline()?
        ))?,
        Observed::Unknown { .. }
    ));
    assert!(matches!(
        rt.block_on(broker.grvt_order_status(
            &scope,
            &GrvtOrderLookup::by_order_id("BTC_USDT_Perp", "oid-1"),
            &clk,
            deadline()?
        ))?,
        Observed::Unknown { .. }
    ));
    let open =
        rt.block_on(broker.grvt_open_orders(&scope, Some("BTC_USDT_Perp"), &clk, deadline()?))?;
    let Observed::Known(rows) = open else {
        return Err("expected Known open_orders".into());
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows.first().map(|r| r.status), Some(GrvtOrderStatus::Open));
    assert_eq!(server.finish()?.len(), 7);
    Ok(())
}

#[test]
fn live_mode_is_rejected_with_zero_http_across_all_read_methods() -> TestResult {
    let server = MockGrvtServer::start(Vec::new())?;
    let broker = read_broker(&server.origin, 10)?;
    let rt = runtime()?;
    let clk = clock()?;
    let scope = live_scope();
    let inst = btc_instrument()?;
    let ledger = ReconcileLedger::new();
    let target = GrvtReconcileTarget::new(sample_intent(), "BTC_USDT_Perp");

    assert!(matches!(
        rt.block_on(broker.quote(&scope, &inst, &clk, deadline()?)),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(matches!(
        rt.block_on(broker.balances(&scope, &clk, deadline()?)),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(matches!(
        rt.block_on(broker.grvt_perp_state(&scope, "BTC_USDT_Perp", &clk, deadline()?)),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(matches!(
        rt.block_on(broker.grvt_order_status(
            &scope,
            &GrvtOrderLookup::by_order_id("BTC_USDT_Perp", "oid-1"),
            &clk,
            deadline()?
        )),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(matches!(
        rt.block_on(broker.grvt_open_orders(&scope, None, &clk, deadline()?)),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(matches!(
        rt.block_on(broker.grvt_reconcile_order(&scope, &target, &ledger, &clk, deadline()?)),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert_eq!(server.finish()?.len(), 0);
    Ok(())
}

#[test]
fn prod_env_grvt_config_is_rejected_by_broker_read_only_with_zero_http() -> TestResult {
    let server = MockGrvtServer::start(Vec::new())?;
    let default_prod = GrvtConfig::new(
        GrvtEnv::Prod,
        Secret::new(SYNTH_API_KEY.to_owned()),
        SUB_ACCOUNT_ID,
    );
    assert_eq!(
        Broker::read_only(BrokerConfig::new().with_grvt(default_prod)).err(),
        Some(ConnectorError::InvalidConfig {
            reason: "grvt_live_mode_forbidden".to_owned(),
        })
    );
    let override_prod = GrvtConfig::new(
        GrvtEnv::Prod,
        Secret::new(SYNTH_API_KEY.to_owned()),
        SUB_ACCOUNT_ID,
    )
    .with_endpoint_overrides(GrvtEndpointOverrides::single(&server.origin));
    assert_eq!(
        Broker::read_only(BrokerConfig::new().with_grvt(override_prod)).err(),
        Some(ConnectorError::InvalidConfig {
            reason: "grvt_live_mode_forbidden".to_owned(),
        })
    );
    assert_eq!(server.finish()?.len(), 0);
    Ok(())
}
