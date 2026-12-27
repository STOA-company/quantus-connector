use std::sync::Arc;

use qb_types::{Currency, Observed, Qty};
use quantus_connector::{
    hl_derive_cloid, hl_order_fingerprint, hl_reference_specs, Broker, BrokerConfig, HlConfig,
    HlEnv, HlExposureTracker, HlFeatureGate, HlGrouping, HlNewOrderRequest, HlOrderClient,
    HlOrderClientConfig, HlOrderSubmitOutcome, HlOrderTypeSpec, HlReconcileTarget, HlTimeInForce,
    HlWriteGuard, LedgerRecord, LedgerState, Mode, OrderLedgerPort, OrderSide, ReconcileStatus,
};
use serde_json::{json, Value};
use tokio::runtime::Builder;

use crate::{
    mock_server::{HlTestLedger, MockHlReply, MockHlServer},
    support::{
        dec, fetch_hl_catalog, hl_account, hl_approval, hl_exposure, hl_intent, hl_isolated,
        hl_market_ref, hl_policy, hl_scope, instant_at, now_instant, sample_meta_and_ctxs_fixture,
        test_builder, test_clock, test_deadline, test_signer, TestResult, NOW_SECS, TEST_USER_ADDR,
        TEST_VAULT_ADDR,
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
fn b2_recovery_rejects_vault_swap_wrong_env_and_non_usdc_record_with_zero_http() -> TestResult {
    let server = MockHlServer::start(vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::status(503, "unavailable"),
    ])?;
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
    let intent = hl_intent("BTC", OrderSide::Buy, 1);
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

    // 1) Vault-bound broker trying to reconcile master order -> Rejected with ZERO HTTP!
    let vault_broker = Broker::read_only(
        BrokerConfig::new().with_hyperliquid(
            HlConfig::new(HlEnv::Testnet)
                .with_feature_gate(HlFeatureGate::read_only_enabled())
                .with_user_address(TEST_VAULT_ADDR)
                .with_base_url_override(&server.origin),
        ),
    )?;
    let vault_target = HlReconcileTarget {
        intent_key: intent.clone(),
        account: hl_account(HlEnv::Testnet, Some(TEST_VAULT_ADDR))?,
        original_request: ord.clone(),
        builder: Some(builder.clone()),
        oid: None,
    };
    assert!(matches!(
        rt.block_on(vault_broker.hl_reconcile_order(&scope, &vault_target, &ledger, &clock, dl))?,
        Observed::Unknown { ref reason } if reason == "hl_reconcile_binding_fingerprint_mismatch"
    ));

    // 2) Master broker called with vault target -> adapter user mismatch!
    let master_broker = Broker::read_only(
        BrokerConfig::new().with_hyperliquid(
            HlConfig::new(HlEnv::Testnet)
                .with_feature_gate(HlFeatureGate::read_only_enabled())
                .with_user_address(TEST_USER_ADDR)
                .with_base_url_override(&server.origin),
        ),
    )?;
    assert!(matches!(
        rt.block_on(master_broker.hl_reconcile_order(&scope, &vault_target, &ledger, &clock, dl))?,
        Observed::Unknown { ref reason } if reason == "hl_reconcile_adapter_user_mismatch"
    ));

    assert_b2_krw_rejected_zero_http(
        &rt,
        &master_broker,
        &ledger,
        &clock,
        dl,
        (&scope, &acct, &ord, &builder),
    )?;
    assert!(!ledger.is_unknown_resolved(&intent));
    // Only the initial catalog + 503 order attempt hit the server (0 reconcile HTTP calls!)
    assert_eq!(server.finish()?.len(), 2);
    Ok(())
}

#[test]
fn b11_sending_recovery_transitions_to_accepted_and_expired_unknown_resolves_idempotently(
) -> TestResult {
    let i1 = hl_intent("BTC", OrderSide::Buy, 1);
    let i2 = hl_intent("BTC", OrderSide::Buy, 2);
    let (cloid1, cloid2) = (hl_derive_cloid(&i1)?, hl_derive_cloid(&i2)?);
    let server = MockHlServer::start(b11_mock_replies(&cloid1, &cloid2))?;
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
    let broker = Broker::read_only(
        BrokerConfig::new().with_hyperliquid(
            HlConfig::new(HlEnv::Testnet)
                .with_feature_gate(HlFeatureGate::read_only_enabled())
                .with_user_address(TEST_USER_ADDR)
                .with_base_url_override(&server.origin),
        ),
    )?;
    let ord = btc_limit_buy(HlEnv::Testnet, "50000")?;

    // Path A: record_outcome fails -> Sending -> verified reconcile transitions Sending -> Accepted & unfreezes!
    ledger.fail_next_record_outcome();
    let fp1 = hl_order_fingerprint(HlEnv::Testnet, &scope, &acct, &i1, &ord, Some(&builder))?;
    let a1 = hl_approval(&i1, &fp1)?;
    let g1 = HlWriteGuard {
        policy: &policy,
        approval: &a1,
        intent_key: &i1,
        scope: &scope,
        account: &acct,
        catalog: &catalog,
    };
    assert!(matches!(
        rt.block_on(client.submit_order(&g1, &ord, &ledger, &clock, dl))?,
        HlOrderSubmitOutcome::PersistenceUncertain { .. }
    ));
    assert!(ledger.is_account_frozen("acct-hl-01"));
    let t1 = HlReconcileTarget {
        intent_key: i1.clone(),
        account: acct.clone(),
        original_request: ord.clone(),
        builder: Some(builder.clone()),
        oid: None,
    };
    assert!(matches!(
        rt.block_on(broker.hl_reconcile_order(&scope, &t1, &ledger, &clock, dl))?,
        Observed::Known(_)
    ));
    assert!(!ledger.is_account_frozen("acct-hl-01"));
    assert!(matches!(
        rt.block_on(ledger.load_record(&i1))?.map(|r| r.state),
        Some(LedgerState::Accepted { .. })
    ));

    assert_b11_path_b_expired_unknown(
        &rt,
        &client,
        &broker,
        &ledger,
        &clock,
        dl,
        (&i2, &scope, &acct, &ord, &builder, &policy, &catalog),
    )?;
    assert_eq!(server.finish()?.len(), 10);
    Ok(())
}

type B2KrwCtx<'a> = (
    &'a quantus_connector::Scope,
    &'a quantus_connector::HlAccountBinding,
    &'a HlNewOrderRequest,
    &'a quantus_connector::HlBuilderConfig,
);

fn assert_b2_krw_rejected_zero_http(
    rt: &tokio::runtime::Runtime,
    master_broker: &Broker,
    ledger: &HlTestLedger,
    clock: &qb_types::time::FixedClock,
    dl: qb_types::time::Deadline,
    (scope, acct, ord, builder): B2KrwCtx<'_>,
) -> TestResult {
    // 3) KRW record seeded in ledger -> currency mismatch rejected before HTTP!
    let krw_intent = hl_intent("BTC", OrderSide::Buy, 2);
    let krw_fp =
        hl_order_fingerprint(HlEnv::Testnet, scope, acct, &krw_intent, ord, Some(builder))?;
    ledger.seed_raw_record(LedgerRecord {
        intent_key: krw_intent.clone(),
        fingerprint: krw_fp,
        client_order_id: hl_derive_cloid(&krw_intent)?,
        requested_qty: Qty::parse("0.01")?,
        order_currency: Currency::new("KRW")?,
        generation: 1,
        attempt_id: 1,
        state: LedgerState::Unknown {
            reason: "seed".to_owned(),
            observed_at: now_instant()?,
        },
        reconciled: None,
    });
    let krw_target = HlReconcileTarget {
        intent_key: krw_intent,
        account: acct.clone(),
        original_request: ord.clone(),
        builder: Some(builder.clone()),
        oid: None,
    };
    assert!(matches!(
        rt.block_on(master_broker.hl_reconcile_order(scope, &krw_target, ledger, clock, dl))?,
        Observed::Unknown { ref reason } if reason == "hl_reconcile_record_currency_mismatch"
    ));
    Ok(())
}

fn b11_mock_replies(cloid1: &str, cloid2: &str) -> Vec<MockHlReply> {
    vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::ok(
            json!({ "status": "ok", "response": { "type": "order", "data": { "statuses": [{ "resting": { "oid": 601 } }] } } }),
        ),
        status_reply("0", 601, cloid1, "filled", "50000"),
        MockHlReply::ok(json!([full_fill(
            ("50000", "0.01"),
            1_763_769_600_200,
            601,
            7001,
            ("0.03", "USDC", "0")
        )])),
        MockHlReply::ok(
            json!({ "status": "ok", "response": { "type": "order", "data": { "statuses": [{ "resting": { "oid": 602 } }] } } }),
        ),
        status_reply("0", 602, cloid2, "filled", "50000"),
        MockHlReply::ok(json!([full_fill(
            ("50000", "0.01"),
            1_763_769_600_300,
            602,
            7002,
            ("0.03", "USDC", "0")
        )])),
        status_reply("0", 602, cloid2, "filled", "50000"),
        MockHlReply::ok(json!([full_fill(
            ("50000", "0.01"),
            1_763_769_600_300,
            602,
            7002,
            ("0.03", "USDC", "0")
        )])),
        MockHlReply::ok(
            json!({ "status": "ok", "response": { "type": "order", "data": { "statuses": [{ "resting": { "oid": 603 } }] } } }),
        ),
    ]
}

type B11PathBCtx<'a> = (
    &'a quantus_connector::IntentKey,
    &'a quantus_connector::Scope,
    &'a quantus_connector::HlAccountBinding,
    &'a HlNewOrderRequest,
    &'a quantus_connector::HlBuilderConfig,
    &'a quantus_connector::PolicySnapshot,
    &'a quantus_connector::HlPerpCatalog,
);

fn assert_b11_path_b_expired_unknown(
    rt: &tokio::runtime::Runtime,
    client: &HlOrderClient<
        quantus_connector::HlK256Signer<quantus_connector::InMemoryHlSignerKeyStore>,
    >,
    broker: &Broker,
    ledger: &HlTestLedger,
    clock: &qb_types::time::FixedClock,
    dl: qb_types::time::Deadline,
    (i2, scope, acct, ord, builder, policy, catalog): B11PathBCtx<'_>,
) -> TestResult {
    // Path B: Sending expires via 120s lease -> Unknown -> verified close resolves + idempotent retry -> i3 succeeds!
    ledger.fail_next_record_outcome();
    let fp2 = hl_order_fingerprint(HlEnv::Testnet, scope, acct, i2, ord, Some(builder))?;
    let a2 = hl_approval(i2, &fp2)?;
    let g2 = HlWriteGuard {
        policy,
        approval: &a2,
        intent_key: i2,
        scope,
        account: acct,
        catalog,
    };
    drop(rt.block_on(client.submit_order(&g2, ord, ledger, clock, dl))?);
    ledger.expire_sending_to_unknown(i2, instant_at(NOW_SECS + 125)?);
    assert!(ledger.is_account_frozen("acct-hl-01"));
    let t2 = HlReconcileTarget {
        intent_key: i2.clone(),
        account: acct.clone(),
        original_request: ord.clone(),
        builder: Some(builder.clone()),
        oid: None,
    };
    assert!(
        matches!(rt.block_on(broker.hl_reconcile_order(scope, &t2, ledger, clock, dl))?, Observed::Known(s) if s.status == ReconcileStatus::Closed)
    );
    assert!(ledger.is_unknown_resolved(i2));
    assert!(!ledger.is_account_frozen("acct-hl-01"));
    // Retry verified close is idempotent!
    assert!(matches!(
        rt.block_on(broker.hl_reconcile_order(scope, &t2, ledger, clock, dl))?,
        Observed::Known(_)
    ));

    let i3 = hl_intent("BTC", OrderSide::Buy, 3);
    let fp3 = hl_order_fingerprint(HlEnv::Testnet, scope, acct, &i3, ord, Some(builder))?;
    let a3 = hl_approval(&i3, &fp3)?;
    let g3 = HlWriteGuard {
        policy,
        approval: &a3,
        intent_key: &i3,
        scope,
        account: acct,
        catalog,
    };
    assert!(matches!(
        rt.block_on(client.submit_order(&g3, ord, ledger, clock, dl))?,
        HlOrderSubmitOutcome::Dispatched { .. }
    ));
    Ok(())
}
