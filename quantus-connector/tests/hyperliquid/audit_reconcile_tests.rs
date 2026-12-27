use std::sync::Arc;

use qb_types::Observed;
use quantus_connector::{
    hl_derive_cloid, hl_order_fingerprint, hl_reference_specs, Broker, BrokerConfig, HlConfig,
    HlEnv, HlExchangeOrderStatus, HlExposureTracker, HlFeatureGate, HlGrouping, HlNewOrderRequest,
    HlOrderClient, HlOrderClientConfig, HlOrderSubmitOutcome, HlOrderTypeSpec, HlReconcileTarget,
    HlTimeInForce, HlWriteGuard, Mode, OrderSide, ReconcileStatus,
};
use serde_json::json;
use tokio::runtime::Builder;

use crate::{
    mock_server::{HlTestLedger, MockHlReply, MockHlServer},
    support::{
        dec, fetch_hl_catalog, hl_account, hl_approval, hl_exposure, hl_intent, hl_isolated,
        hl_market_ref, hl_policy, hl_scope, sample_meta_and_ctxs_fixture, test_builder, test_clock,
        test_deadline, test_signer, TestResult, TEST_USER_ADDR,
    },
};

pub fn order_status_reply(
    side: &str,
    sz: &str,
    oid: u64,
    cloid: &str,
    status: &str,
) -> MockHlReply {
    MockHlReply::ok(json!({
        "status": "order",
        "order": {
            "order": {
                "coin": "BTC", "side": side, "limitPx": "47625", "sz": sz,
                "origSz": "0.01", "oid": oid, "timestamp": 1_763_769_600_000_u64,
                "cloid": cloid
            },
            "status": status, "statusTimestamp": 1_763_769_601_000_u64
        }
    }))
}

fn fill_json(sz: &str, time_ms: u64, oid: u64, tid: u64) -> serde_json::Value {
    json!({
        "coin": "BTC", "px": "47625", "sz": sz, "side": "B",
        "time": time_ms, "oid": oid, "tid": tid, "fee": "0.03",
        "feeToken": "USDC", "crossed": true, "closedPnl": "0", "hash": "0xf"
    })
}

pub fn seed_unknown_order(
    rt: &tokio::runtime::Runtime,
    origin: &str,
    ledger: &HlTestLedger,
) -> TestResult<(
    quantus_connector::IntentKey,
    HlNewOrderRequest,
    quantus_connector::HlBuilderConfig,
)> {
    let (clock, dl) = (test_clock()?, test_deadline()?);
    let (scope, acct, builder, policy) = (
        hl_scope(Mode::Demo),
        hl_account(HlEnv::Testnet, None)?,
        test_builder(HlEnv::Testnet, 10)?,
        hl_policy(Mode::Demo, "50000")?,
    );
    let catalog = fetch_hl_catalog(rt, origin, HlEnv::Testnet, &clock)?;
    let intent = hl_intent("BTC", OrderSide::Buy, 1);
    let ord = HlNewOrderRequest {
        spec: hl_reference_specs().first().ok_or("missing BTC")?.clone(),
        side: OrderSide::Buy,
        size: dec("0.01")?,
        limit_px: dec("47625")?,
        market_ref: hl_market_ref(HlEnv::Testnet, "BTC", "47625")?,
        exposure: hl_exposure(HlEnv::Testnet, "10000", "0", "0", "0")?,
        margin_mode: Some(hl_isolated(HlEnv::Testnet, TEST_USER_ADDR, "BTC")?),
        order_type: HlOrderTypeSpec::Limit {
            tif: HlTimeInForce::Ioc,
        },
        reduce_only: false,
        grouping: HlGrouping::Na,
        cloid_override: None,
        attach_builder: true,
    };
    let fp = hl_order_fingerprint(HlEnv::Testnet, &scope, &acct, &intent, &ord, Some(&builder))?;
    let app = hl_approval(&intent, &fp)?;
    let guard = HlWriteGuard {
        policy: &policy,
        approval: &app,
        intent_key: &intent,
        scope: &scope,
        account: &acct,
        catalog: &catalog,
    };
    let gate = HlFeatureGate::disabled()
        .with_adapter_enabled(true)
        .with_allow_real_orders(true);
    let client = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_feature_gate(gate)
            .with_builder(builder.clone())
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(origin),
        test_signer(false)?,
    )?;
    let sub = rt.block_on(client.submit_order(&guard, &ord, ledger, &clock, dl))?;
    assert!(matches!(
        sub,
        HlOrderSubmitOutcome::Dispatched {
            status: HlExchangeOrderStatus::PendingReconcile { .. },
            ..
        }
    ));
    Ok((intent, ord, builder))
}

fn fill_seq_by_tid(snap: &quantus_connector::ReconcileSnapshot, tid: u64) -> Option<u64> {
    let prefix = format!("hl-tid-{tid}:");
    snap.fills
        .values()
        .find(|f| f.execution_id.starts_with(&prefix))
        .map(|f| f.sequence)
}

#[test]
fn p1_12_reconcile_rejects_wrong_trade_and_delayed_missing_fills() -> TestResult {
    let intent_key = hl_intent("BTC", OrderSide::Buy, 1);
    let cloid = hl_derive_cloid(&intent_key)?;
    let server = MockHlServer::start(vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::status(503, "unavailable"),
        order_status_reply(
            "A",
            "0",
            9999,
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "filled",
        ),
        order_status_reply("B", "0.006", 8001, &cloid, "canceled"),
        MockHlReply::ok(json!([])),
    ])?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, dl, ledger) = (test_clock()?, test_deadline()?, HlTestLedger::new());
    let (intent, ord, builder) = seed_unknown_order(&rt, &server.origin, &ledger)?;
    let broker = Broker::read_only(
        BrokerConfig::new().with_hyperliquid(
            HlConfig::new(HlEnv::Testnet)
                .with_feature_gate(HlFeatureGate::read_only_enabled())
                .with_user_address(TEST_USER_ADDR)
                .with_base_url_override(&server.origin),
        ),
    )?;
    let target = HlReconcileTarget {
        intent_key: intent,
        account: hl_account(HlEnv::Testnet, None)?,
        original_request: ord,
        builder: Some(builder),
        oid: None,
    };
    let scope = hl_scope(Mode::Demo);
    assert!(matches!(
        rt.block_on(broker.hl_reconcile_order(&scope, &target, &ledger, &clock, dl))?,
        Observed::Unknown { .. }
    ));
    assert!(matches!(
        rt.block_on(broker.hl_reconcile_order(&scope, &target, &ledger, &clock, dl))?,
        Observed::Unknown { ref reason } if reason == "hl_reconcile_missing_fills_for_canceled_order"
    ));
    assert_eq!(server.finish()?.len(), 5);
    Ok(())
}

#[test]
fn reordered_fills_preserve_sequence_and_conflicting_tid_fails_closed() -> TestResult {
    let intent_key = hl_intent("BTC", OrderSide::Buy, 1);
    let cloid = hl_derive_cloid(&intent_key)?;
    let server = MockHlServer::start(vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::status(503, "unavailable"),
        order_status_reply("B", "0.008", 8001, &cloid, "open"),
        MockHlReply::ok(json!([fill_json("0.002", 1_763_769_600_200, 8001, 502)])),
        order_status_reply("B", "0.006", 8001, &cloid, "canceled"),
        MockHlReply::ok(json!([fill_json("0.004", 1_763_769_600_200, 8001, 502)])),
        order_status_reply("B", "0.006", 8001, &cloid, "canceled"),
        MockHlReply::ok(json!([
            fill_json("0.002", 1_763_769_600_100, 8001, 501),
            fill_json("0.002", 1_763_769_600_200, 8001, 502),
        ])),
    ])?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, dl, ledger) = (test_clock()?, test_deadline()?, HlTestLedger::new());
    let (intent, ord, builder) = seed_unknown_order(&rt, &server.origin, &ledger)?;
    let broker = Broker::read_only(
        BrokerConfig::new().with_hyperliquid(
            HlConfig::new(HlEnv::Testnet)
                .with_feature_gate(HlFeatureGate::read_only_enabled())
                .with_user_address(TEST_USER_ADDR)
                .with_base_url_override(&server.origin),
        ),
    )?;
    let target = HlReconcileTarget {
        intent_key: intent.clone(),
        account: hl_account(HlEnv::Testnet, None)?,
        original_request: ord,
        builder: Some(builder),
        oid: None,
    };
    let scope = hl_scope(Mode::Demo);

    let Observed::Known(s1) =
        rt.block_on(broker.hl_reconcile_order(&scope, &target, &ledger, &clock, dl))?
    else {
        return Err("expected Known open".into());
    };
    assert_eq!(s1.status, ReconcileStatus::Open);
    assert_eq!(fill_seq_by_tid(&s1, 502), Some(1));
    assert!(!ledger.is_unknown_resolved(&intent));

    assert!(matches!(
        rt.block_on(broker.hl_reconcile_order(&scope, &target, &ledger, &clock, dl))?,
        Observed::Unknown { ref reason } if reason == "hl_reconcile_conflicting_fill_tid"
    ));

    let Observed::Known(s3) =
        rt.block_on(broker.hl_reconcile_order(&scope, &target, &ledger, &clock, dl))?
    else {
        return Err("expected Known closed".into());
    };
    assert_eq!(s3.status, ReconcileStatus::Closed);
    assert_eq!(s3.cumulative_filled.value(), "0.004");
    assert_eq!(s3.confirmed_cancelled.value(), "0.006");
    assert_eq!(fill_seq_by_tid(&s3, 502), Some(1));
    assert_eq!(fill_seq_by_tid(&s3, 501), Some(2));
    assert!(ledger.is_unknown_resolved(&intent));
    assert_eq!(server.finish()?.len(), 8);
    Ok(())
}
