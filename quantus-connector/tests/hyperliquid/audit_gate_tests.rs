use std::sync::Arc;

use qb_types::{time::UtcInstant, Currency, Money, Qty};
use quantus_connector::{
    hl_cancel_by_cloid_fingerprint, hl_cancel_fingerprint, hl_derive_cloid, hl_order_fingerprint,
    hl_reference_specs, Broker, BrokerConfig, HlCancelByCloidRequest, HlCancelRequest, HlConfig,
    HlEnv, HlErrorKind, HlExposureTracker, HlFeatureGate, HlGrouping, HlNewOrderRequest,
    HlOrderClient, HlOrderClientConfig, HlOrderSubmitOutcome, HlOrderTypeSpec, HlTimeInForce,
    HlWriteGuard, LedgerRecord, LedgerState, Mode, OrderSide,
};
use time::OffsetDateTime;
use tokio::runtime::Builder;

use crate::{
    mock_server::{HlTestLedger, MockHlReply, MockHlServer},
    support::{
        dec, fetch_hl_catalog, hl_account, hl_approval, hl_exposure, hl_intent, hl_isolated,
        hl_market_ref, hl_policy, hl_scope, now_instant, sample_meta_and_ctxs_fixture,
        test_builder, test_clock, test_deadline, test_signer, SequenceClock, TestResult,
        EXPIRES_SECS, NOW_SECS, TEST_USER_ADDR, TEST_VAULT_ADDR,
    },
};

fn write_gate() -> HlFeatureGate {
    HlFeatureGate::disabled()
        .with_adapter_enabled(true)
        .with_allow_real_orders(true)
}

fn make_order(
    side: OrderSide,
    size: &str,
    limit_px: &str,
    ref_px: &str,
    cloid_override: Option<&str>,
) -> TestResult<HlNewOrderRequest> {
    let btc = hl_reference_specs().first().ok_or("missing BTC")?.clone();
    Ok(HlNewOrderRequest {
        spec: btc,
        side,
        size: dec(size)?,
        limit_px: dec(limit_px)?,
        market_ref: hl_market_ref(HlEnv::Testnet, "BTC", ref_px)?,
        exposure: hl_exposure(HlEnv::Testnet, "10000", "0", "0", "0")?,
        margin_mode: Some(hl_isolated(HlEnv::Testnet, TEST_USER_ADDR, "BTC")?),
        order_type: HlOrderTypeSpec::Limit {
            tif: HlTimeInForce::Ioc,
        },
        reduce_only: false,
        grouping: HlGrouping::Na,
        cloid_override: cloid_override.map(str::to_owned),
        attach_builder: true,
    })
}

#[test]
fn override_blocks_external_hosts_for_both_broker_and_order_client() -> TestResult {
    let bad_cfg = HlConfig::new(HlEnv::Testnet)
        .with_feature_gate(HlFeatureGate::read_only_enabled())
        .with_base_url_override("https://api.hyperliquid-testnet.xyz");
    assert!(Broker::read_only(BrokerConfig::new().with_hyperliquid(bad_cfg)).is_err());

    let bad_port = HlConfig::new(HlEnv::Testnet)
        .with_feature_gate(HlFeatureGate::read_only_enabled())
        .with_approved_external_read_hosts(true)
        .with_base_url_override("https://api.hyperliquid-testnet.xyz:8443");
    assert!(Broker::read_only(BrokerConfig::new().with_hyperliquid(bad_port)).is_err());

    let acct = hl_account(HlEnv::Testnet, None)?;
    let ord_bad = HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
        .with_base_url_override("https://api.hyperliquid-testnet.xyz");
    assert!(HlOrderClient::new(ord_bad, test_signer(false)?).is_err());

    let ord_port = HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
        .with_allow_external_host(true)
        .with_base_url_override("https://api.hyperliquid-testnet.xyz:8443");
    assert!(HlOrderClient::new(ord_port, test_signer(false)?).is_err());
    Ok(())
}

/// The same order backed by valid vault evidence, so only the approval's account can mismatch.
fn with_vault_evidence(order: &HlNewOrderRequest) -> TestResult<HlNewOrderRequest> {
    let mut order = order.clone();
    order.exposure.trading_user_address = TEST_VAULT_ADDR.to_owned();
    order.margin_mode = Some(hl_isolated(HlEnv::Testnet, TEST_VAULT_ADDR, "BTC")?);
    Ok(order)
}

#[test]
fn vault_change_invalidates_approval_and_wrong_signer_key_is_blocked() -> TestResult {
    let server = MockHlServer::start(vec![MockHlReply::ok(sample_meta_and_ctxs_fixture())])?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, dl, ledger) = (test_clock()?, test_deadline()?, HlTestLedger::new());
    let (scope, intent, policy) = (
        hl_scope(Mode::Demo),
        hl_intent("BTC", OrderSide::Buy, 1),
        hl_policy(Mode::Demo, "50000")?,
    );
    let builder = test_builder(HlEnv::Testnet, 10)?;
    let catalog = fetch_hl_catalog(&rt, &server.origin, HlEnv::Testnet, &clock)?;
    let ord = make_order(OrderSide::Buy, "0.01", "47625", "47625", None)?;
    let master_acct = hl_account(HlEnv::Testnet, None)?;
    let vault_acct = hl_account(HlEnv::Testnet, Some(TEST_VAULT_ADDR))?;
    let fp_master = hl_order_fingerprint(
        HlEnv::Testnet,
        &scope,
        &master_acct,
        &intent,
        &ord,
        Some(&builder),
    )?;
    let app_master = hl_approval(&intent, &fp_master)?;
    let vault_ord = with_vault_evidence(&ord)?;
    let fp_vault_ord = hl_order_fingerprint(
        HlEnv::Testnet,
        &scope,
        &master_acct,
        &intent,
        &vault_ord,
        Some(&builder),
    )?;
    let app_vault_ord = hl_approval(&intent, &fp_vault_ord)?;

    let vault_client = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, vault_acct.clone(), "agent-key-1")
            .with_feature_gate(write_gate())
            .with_builder(builder.clone())
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;
    let guard_vault = HlWriteGuard {
        policy: &policy,
        approval: &app_vault_ord,
        intent_key: &intent,
        scope: &scope,
        account: &vault_acct,
        catalog: &catalog,
    };
    assert_eq!(
        rt.block_on(vault_client.submit_order(&guard_vault, &vault_ord, &ledger, &clock, dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::InvalidOrderSpec)
    );

    let wrong_client = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, master_acct.clone(), "wrong-key")
            .with_feature_gate(write_gate())
            .with_builder(builder)
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;
    let guard_master = HlWriteGuard {
        policy: &policy,
        approval: &app_master,
        intent_key: &intent,
        scope: &scope,
        account: &master_acct,
        catalog: &catalog,
    };
    assert_eq!(
        rt.block_on(wrong_client.submit_order(&guard_master, &ord, &ledger, &clock, dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::SignatureError)
    );
    assert_eq!(ledger.claim_calls(), 0);
    assert!(server.finish()?.iter().all(|r| r.path == "/info"));
    Ok(())
}

#[test]
fn future_approval_and_pre_send_expiry_never_dispatch() -> TestResult {
    let server = MockHlServer::start(vec![MockHlReply::ok(sample_meta_and_ctxs_fixture())])?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, dl, ledger) = (test_clock()?, test_deadline()?, HlTestLedger::new());
    let (scope, intent, policy) = (
        hl_scope(Mode::Demo),
        hl_intent("BTC", OrderSide::Buy, 1),
        hl_policy(Mode::Demo, "50000")?,
    );
    let acct = hl_account(HlEnv::Testnet, None)?;
    let catalog = fetch_hl_catalog(&rt, &server.origin, HlEnv::Testnet, &clock)?;
    let builder = test_builder(HlEnv::Testnet, 10)?;
    let ord = make_order(OrderSide::Buy, "0.01", "47625", "47625", None)?;
    let fp = hl_order_fingerprint(HlEnv::Testnet, &scope, &acct, &intent, &ord, Some(&builder))?;
    let mut future_app = hl_approval(&intent, &fp)?;
    future_app.approved_at =
        UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(NOW_SECS + 60)?)?;
    let client = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_feature_gate(write_gate())
            .with_builder(builder)
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;
    let future_guard = HlWriteGuard {
        policy: &policy,
        approval: &future_app,
        intent_key: &intent,
        scope: &scope,
        account: &acct,
        catalog: &catalog,
    };
    assert_eq!(
        rt.block_on(client.submit_order(&future_guard, &ord, &ledger, &clock, dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::LiveModeForbidden)
    );

    let seq_clock = SequenceClock::from_unix_secs(&[NOW_SECS, EXPIRES_SECS])?;
    let ok_app = hl_approval(&intent, &fp)?;
    let ok_guard = HlWriteGuard {
        policy: &policy,
        approval: &ok_app,
        intent_key: &intent,
        scope: &scope,
        account: &acct,
        catalog: &catalog,
    };
    let out = rt.block_on(client.submit_order(&ok_guard, &ord, &ledger, &seq_clock, dl))?;
    assert!(matches!(out, HlOrderSubmitOutcome::NotSent { .. }));
    assert!(server.finish()?.iter().all(|r| r.path == "/info"));
    Ok(())
}

#[test]
fn cancel_binds_mode_and_fences_account_generation() -> TestResult {
    let server = MockHlServer::start(vec![MockHlReply::ok(sample_meta_and_ctxs_fixture())])?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, dl, ledger) = (test_clock()?, test_deadline()?, HlTestLedger::new());
    let acct = hl_account(HlEnv::Testnet, None)?;
    let catalog = fetch_hl_catalog(&rt, &server.origin, HlEnv::Testnet, &clock)?;
    let builder = test_builder(HlEnv::Testnet, 10)?;
    let parent = hl_intent("BTC", OrderSide::Buy, 1);
    let intent = hl_intent("BTC", OrderSide::Buy, 90);
    let cloid_req = HlCancelByCloidRequest {
        parent_intent_key: parent.clone(),
        full_remaining_qty: Qty::parse("0.01")?,
        asset_index: 0,
        coin: "BTC".to_owned(),
        cloid: hl_derive_cloid(&parent)?,
    };
    let fp_demo = hl_cancel_by_cloid_fingerprint(
        HlEnv::Testnet,
        &hl_scope(Mode::Demo),
        &acct,
        &intent,
        &cloid_req,
    )?;
    let fp_live = hl_cancel_by_cloid_fingerprint(
        HlEnv::Testnet,
        &hl_scope(Mode::Live),
        &acct,
        &intent,
        &cloid_req,
    )?;
    assert_ne!(fp_demo, fp_live);

    ledger.seed_raw_record(LedgerRecord {
        intent_key: parent.clone(),
        fingerprint: fp_demo.clone(),
        client_order_id: hl_derive_cloid(&parent)?,
        requested_qty: Qty::parse("0.01")?,
        order_currency: Currency::new("USDC")?,
        generation: 1,
        attempt_id: 1,
        state: LedgerState::Accepted {
            vendor_id: "12345".to_owned(),
            accepted_qty: Qty::parse("0.01")?,
            observed_at: now_instant()?,
        },
        reconciled: None,
    });
    ledger.set_generation("acct-hl-01", 2);
    let (scope, policy) = (hl_scope(Mode::Demo), hl_policy(Mode::Demo, "50000")?);
    let cancel_req = HlCancelRequest {
        parent_intent_key: parent,
        full_remaining_qty: Qty::parse("0.01")?,
        asset_index: 0,
        coin: "BTC".to_owned(),
        oid: 12345,
    };
    let cfp = hl_cancel_fingerprint(HlEnv::Testnet, &scope, &acct, &intent, &cancel_req)?;
    let capp = hl_approval(&intent, &cfp)?;
    let cguard = HlWriteGuard {
        policy: &policy,
        approval: &capp,
        intent_key: &intent,
        scope: &scope,
        account: &acct,
        catalog: &catalog,
    };
    let client = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_feature_gate(write_gate())
            .with_builder(builder)
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;
    assert_eq!(
        rt.block_on(client.cancel_order(&cguard, &cancel_req, &ledger, &clock, dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::IdempotencyConflict)
    );
    assert!(server.finish()?.iter().all(|r| r.path == "/info"));
    Ok(())
}

#[test]
fn currency_mismatch_and_sell_reference_exposure_rejected() -> TestResult {
    let server = MockHlServer::start(vec![MockHlReply::ok(sample_meta_and_ctxs_fixture())])?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, dl, ledger) = (test_clock()?, test_deadline()?, HlTestLedger::new());
    let (scope, acct, builder) = (
        hl_scope(Mode::Demo),
        hl_account(HlEnv::Testnet, None)?,
        test_builder(HlEnv::Testnet, 10)?,
    );
    let catalog = fetch_hl_catalog(&rt, &server.origin, HlEnv::Testnet, &clock)?;
    let client = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_feature_gate(write_gate())
            .with_builder(builder.clone())
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;

    let i1 = hl_intent("BTC", OrderSide::Buy, 1);
    let ord1 = make_order(OrderSide::Buy, "0.01", "50000", "50000", None)?;
    let mut krw_policy = hl_policy(Mode::Demo, "1000")?;
    krw_policy.max_notional = Money::parse("1000", Currency::new("KRW")?)?;
    let fp1 = hl_order_fingerprint(HlEnv::Testnet, &scope, &acct, &i1, &ord1, Some(&builder))?;
    let a1 = hl_approval(&i1, &fp1)?;
    let g1 = HlWriteGuard {
        policy: &krw_policy,
        approval: &a1,
        intent_key: &i1,
        scope: &scope,
        account: &acct,
        catalog: &catalog,
    };
    assert_eq!(
        rt.block_on(client.submit_order(&g1, &ord1, &ledger, &clock, dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::InvalidOrderSpec)
    );

    let i2 = hl_intent("BTC", OrderSide::Sell, 2);
    let ord2 = make_order(OrderSide::Sell, "0.01", "49750", "50000", None)?;
    let p498 = hl_policy(Mode::Demo, "498")?;
    let fp2 = hl_order_fingerprint(HlEnv::Testnet, &scope, &acct, &i2, &ord2, Some(&builder))?;
    let a2 = hl_approval(&i2, &fp2)?;
    let g2 = HlWriteGuard {
        policy: &p498,
        approval: &a2,
        intent_key: &i2,
        scope: &scope,
        account: &acct,
        catalog: &catalog,
    };
    assert_eq!(
        rt.block_on(client.submit_order(&g2, &ord2, &ledger, &clock, dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::InvalidOrderSpec)
    );
    assert!(server.finish()?.iter().all(|r| r.path == "/info"));
    Ok(())
}
