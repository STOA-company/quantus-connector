use std::sync::Arc;

use qb_types::Observed;
use quantus_connector::{
    hl_derive_cloid, hl_order_fingerprint, hl_reference_specs, Broker, BrokerConfig, HlConfig,
    HlEnv, HlExposureTracker, HlFeatureGate, HlGrouping, HlNewOrderRequest, HlOrderClient,
    HlOrderClientConfig, HlOrderTypeSpec, HlReconcileTarget, HlTimeInForce, HlWriteGuard, Mode,
    OrderSide, ReconcileStatus, HL_USER_FILLS_PAGE_LIMIT,
};
use serde_json::{json, Value};
use tokio::runtime::Builder;

use crate::{
    mock_server::{HlTestLedger, MockHlReply, MockHlServer},
    support::{
        dec, fetch_hl_catalog, hl_account, hl_approval, hl_exposure, hl_intent, hl_isolated,
        hl_market_ref, hl_policy, hl_scope, sample_meta_and_ctxs_fixture, test_builder, test_clock,
        test_deadline, test_signer, TestResult, TEST_USER_ADDR,
    },
};

fn write_gate() -> HlFeatureGate {
    HlFeatureGate::disabled()
        .with_adapter_enabled(true)
        .with_allow_real_orders(true)
}

fn btc_limit_buy(env: HlEnv, px: &str) -> TestResult<HlNewOrderRequest> {
    let btc = hl_reference_specs().first().ok_or("missing BTC")?.clone();
    Ok(HlNewOrderRequest {
        spec: btc,
        side: OrderSide::Buy,
        size: dec("0.01")?,
        limit_px: dec(px)?,
        market_ref: hl_market_ref(env, "BTC", px)?,
        exposure: hl_exposure(env, "10000", "0", "0", "0")?,
        margin_mode: Some(hl_isolated(env, TEST_USER_ADDR, "BTC")?),
        order_type: HlOrderTypeSpec::Limit {
            tif: HlTimeInForce::Gtc,
        },
        reduce_only: false,
        grouping: HlGrouping::Na,
        cloid_override: None,
        attach_builder: true,
    })
}

fn status_reply(sz: &str, oid: u64, cloid: &str, status: &str, limit_px: &str) -> MockHlReply {
    MockHlReply::ok(json!({
        "status": "order",
        "order": {
            "order": {
                "coin": "BTC", "side": "B", "limitPx": limit_px, "sz": sz,
                "origSz": "0.01", "oid": oid, "timestamp": 1_763_769_600_000_u64,
                "cloid": cloid
            },
            "status": status, "statusTimestamp": 1_763_769_601_000_u64
        }
    }))
}

fn full_fill(
    (px, sz): (&str, &str),
    time_ms: u64,
    oid: u64,
    tid: u64,
    (fee, fee_tok, pnl): (&str, &str, &str),
) -> Value {
    json!({
        "coin": "BTC", "px": px, "sz": sz, "side": "B", "time": time_ms,
        "oid": oid, "tid": tid, "fee": fee, "feeToken": fee_tok,
        "crossed": true, "closedPnl": pnl, "hash": "0xf1"
    })
}

#[test]
fn b12_b13_b14_pagination_saturation_economic_conflicts_and_contradictory_evidence_stay_unknown(
) -> TestResult {
    let intent = hl_intent("BTC", OrderSide::Buy, 1);
    let cloid = hl_derive_cloid(&intent)?;
    let t0 = 1_763_769_600_000_u64;
    let server = MockHlServer::start(b12_b13_b14_mock_replies(&cloid, t0))?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, dl, ledger) = (test_clock()?, test_deadline()?, HlTestLedger::new());
    let catalog = fetch_hl_catalog(&rt, &server.origin, HlEnv::Testnet, &clock)?;
    let (scope, acct, policy, builder) = (
        hl_scope(Mode::Demo),
        hl_account(HlEnv::Testnet, None)?,
        hl_policy(Mode::Demo, "50000")?,
        test_builder(HlEnv::Testnet, 10)?,
    );
    let client = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_feature_gate(write_gate())
            .with_builder(builder.clone())
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;
    let ord = btc_limit_buy(HlEnv::Testnet, "50000")?;
    let fp = hl_order_fingerprint(HlEnv::Testnet, &scope, &acct, &intent, &ord, Some(&builder))?;
    let app = hl_approval(&intent, &fp)?;
    let g = HlWriteGuard {
        policy: &policy,
        approval: &app,
        intent_key: &intent,
        scope: &scope,
        account: &acct,
        catalog: &catalog,
    };
    drop(rt.block_on(client.submit_order(&g, &ord, &ledger, &clock, dl))?);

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
        account: acct,
        original_request: ord,
        builder: Some(builder),
        oid: None,
    };

    assert!(
        matches!(rt.block_on(broker.hl_reconcile_order(&scope, &target, &ledger, &clock, dl))?, Observed::Unknown { ref reason } if reason == "hl_reconcile_fills_millisecond_saturated")
    );
    assert!(
        matches!(rt.block_on(broker.hl_reconcile_order(&scope, &target, &ledger, &clock, dl))?, Observed::Unknown { ref reason } if reason == "hl_reconcile_open_status_zero_remaining")
    );
    assert!(
        matches!(rt.block_on(broker.hl_reconcile_order(&scope, &target, &ledger, &clock, dl))?, Observed::Unknown { ref reason } if reason == "hl_reconcile_fill_price_exceeds_buy_limit")
    );
    assert!(
        matches!(rt.block_on(broker.hl_reconcile_order(&scope, &target, &ledger, &clock, dl))?, Observed::Unknown { ref reason } if reason == "hl_reconcile_conflicting_fill_tid")
    );
    assert!(
        matches!(rt.block_on(broker.hl_reconcile_order(&scope, &target, &ledger, &clock, dl))?, Observed::Unknown { ref reason } if reason == "hl_reconcile_conflicting_fill_tid")
    );
    assert!(
        matches!(rt.block_on(broker.hl_reconcile_order(&scope, &target, &ledger, &clock, dl))?, Observed::Known(s) if s.status == ReconcileStatus::Open)
    );
    assert!(
        matches!(rt.block_on(broker.hl_reconcile_order(&scope, &target, &ledger, &clock, dl))?, Observed::Unknown { ref reason } if reason == "hl_reconcile_conflicting_fill_tid")
    );
    assert!(!ledger.is_unknown_resolved(&intent));
    assert_eq!(server.finish()?.len(), 16);
    Ok(())
}

fn b12_b13_b14_mock_replies(cloid: &str, t0: u64) -> Vec<MockHlReply> {
    let saturated_page: Vec<Value> = (0..HL_USER_FILLS_PAGE_LIMIT)
        .map(|idx| {
            full_fill(
                ("50000", "0.01"),
                t0,
                if idx == 0 { 801 } else { 999_999 },
                10_000 + u64::try_from(idx).unwrap_or(0),
                ("0.03", "USDC", "0"),
            )
        })
        .collect();
    let mut out = vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::status(503, "unavailable"),
        // 1) B12 saturated 2,000 fills at single millisecond T -> Unknown!
        status_reply("0", 801, cloid, "filled", "50000"),
        MockHlReply::ok(Value::Array(saturated_page)),
        // 2) B14 status=open with remaining_sz=0 -> Unknown!
        status_reply("0", 801, cloid, "open", "50000"),
        MockHlReply::ok(json!([full_fill(
            ("50000", "0.01"),
            t0 + 100,
            801,
            2001,
            ("0.03", "USDC", "0")
        )])),
        // 3) B14 buy limit 50,000 filled at 60,000 -> Unknown!
        status_reply("0", 801, cloid, "filled", "50000"),
        MockHlReply::ok(json!([full_fill(
            ("60000", "0.01"),
            t0 + 100,
            801,
            2002,
            ("0.03", "USDC", "0")
        )])),
    ];
    out.extend(b13_conflict_replies(cloid, t0));
    out
}

fn b13_conflict_replies(cloid: &str, t0: u64) -> Vec<MockHlReply> {
    vec![
        // 4) B13 duplicate TID within poll: differing fee (1.50 vs 0.03), differing feeToken, differing closedPnl, 50ms shift
        status_reply("0", 801, cloid, "filled", "50000"),
        MockHlReply::ok(json!([
            full_fill(
                ("50000", "0.01"),
                t0 + 100,
                801,
                2003,
                ("0.03", "USDC", "0")
            ),
            full_fill(
                ("50000", "0.01"),
                t0 + 100,
                801,
                2003,
                ("1.50", "USDC", "0")
            ),
        ])),
        status_reply("0", 801, cloid, "filled", "50000"),
        MockHlReply::ok(json!([
            full_fill(
                ("50000", "0.01"),
                t0 + 100,
                801,
                2004,
                ("0.03", "USDC", "0")
            ),
            full_fill(
                ("50000", "0.01"),
                t0 + 150,
                801,
                2004,
                ("0.03", "USDC", "0")
            ),
        ])),
        // 5) B13 cross-poll: Poll 1 records open partial fill with fee=0.03, Poll 2 mutates same TID to fee=1.50 -> Unknown!
        status_reply("0.005", 801, cloid, "open", "50000"),
        MockHlReply::ok(json!([full_fill(
            ("50000", "0.005"),
            t0 + 100,
            801,
            2005,
            ("0.03", "USDC", "0")
        )])),
        status_reply("0", 801, cloid, "filled", "50000"),
        MockHlReply::ok(json!([
            full_fill(
                ("50000", "0.005"),
                t0 + 100,
                801,
                2005,
                ("1.50", "USDC", "0")
            ),
            full_fill(
                ("50000", "0.005"),
                t0 + 200,
                801,
                2006,
                ("0.03", "USDC", "0")
            ),
        ])),
    ]
}
