use std::sync::Arc;

use quantus_connector::{
    hl_order_fingerprint, hl_reference_specs, HlEnv, HlErrorKind, HlExposureTracker, HlFeatureGate,
    HlGrouping, HlNewOrderRequest, HlOrderClient, HlOrderClientConfig, HlOrderTypeSpec,
    HlTimeInForce, HlWriteGuard, Mode, OrderSide,
};
use tokio::runtime::Builder;

use crate::{
    mock_server::{HlTestLedger, MockHlReply, MockHlServer},
    support::{
        dec, fetch_hl_catalog, hl_account, hl_approval, hl_exposure, hl_intent, hl_isolated,
        hl_market_ref, hl_policy, hl_scope, sample_meta_and_ctxs_fixture, test_builder, test_clock,
        test_deadline, test_signer, TestResult, TEST_USER_ADDR,
    },
};

fn btc_order(
    env: HlEnv,
    size: &str,
    price: &str,
    reduce_only: bool,
    attach_builder: bool,
    current_gross: &str,
) -> TestResult<HlNewOrderRequest> {
    let specs = hl_reference_specs();
    let btc = specs.first().ok_or("missing BTC spec")?.clone();
    Ok(HlNewOrderRequest {
        spec: btc,
        side: OrderSide::Buy,
        size: dec(size)?,
        limit_px: dec(price)?,
        market_ref: hl_market_ref(env, "BTC", price)?,
        exposure: hl_exposure(env, "10000", current_gross, "0", "0")?,
        margin_mode: Some(hl_isolated(env, TEST_USER_ADDR, "BTC")?),
        order_type: HlOrderTypeSpec::Limit {
            tif: HlTimeInForce::Ioc,
        },
        reduce_only,
        grouping: HlGrouping::Na,
        cloid_override: None,
        attach_builder,
    })
}

fn testnet_write_gate() -> HlFeatureGate {
    HlFeatureGate::disabled()
        .with_adapter_enabled(true)
        .with_allow_real_orders(true)
}

#[test]
fn fail_closed_gates_emit_zero_http_and_zero_ledger_claims() -> TestResult {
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
    let (builder, ord) = (
        test_builder(HlEnv::Testnet, 10)?,
        btc_order(HlEnv::Testnet, "0.01", "47625", false, true, "0")?,
    );
    let fp = hl_order_fingerprint(HlEnv::Testnet, &scope, &acct, &intent, &ord, Some(&builder))?;
    let approval = hl_approval(&intent, &fp)?;
    let guard = HlWriteGuard {
        policy: &policy,
        approval: &approval,
        intent_key: &intent,
        scope: &scope,
        account: &acct,
        catalog: &catalog,
    };

    let c_disabled = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_builder(builder.clone())
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;
    assert_eq!(
        rt.block_on(c_disabled.submit_order(&guard, &ord, &ledger, &clock, dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::FeatureDisabled)
    );

    let c_ro = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_feature_gate(HlFeatureGate::read_only_enabled())
            .with_builder(builder.clone())
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;
    assert_eq!(
        rt.block_on(c_ro.submit_order(&guard, &ord, &ledger, &clock, dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::LiveModeForbidden)
    );

    let c_no_builder = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_feature_gate(testnet_write_gate())
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;
    assert_eq!(
        rt.block_on(c_no_builder.submit_order(&guard, &ord, &ledger, &clock, dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::BuilderNotConfigured)
    );

    assert_eq!(ledger.claim_calls(), 0);
    let seen = server.finish()?;
    assert!(seen.iter().all(|r| r.path == "/info"));
    Ok(())
}

#[test]
fn fail_closed_mainnet_live_gate_emits_zero_http() -> TestResult {
    let server = MockHlServer::start(vec![MockHlReply::ok(sample_meta_and_ctxs_fixture())])?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, dl, ledger) = (test_clock()?, test_deadline()?, HlTestLedger::new());
    let intent = hl_intent("BTC", OrderSide::Buy, 1);
    let (builder, ord) = (
        test_builder(HlEnv::Mainnet, 10)?,
        btc_order(HlEnv::Mainnet, "0.01", "47625", false, true, "0")?,
    );
    let (live_scope, live_policy) = (hl_scope(Mode::Live), hl_policy(Mode::Live, "50000")?);
    let live_acct = hl_account(HlEnv::Mainnet, None)?;
    let live_cat = fetch_hl_catalog(&rt, &server.origin, HlEnv::Mainnet, &clock)?;
    let live_fp = hl_order_fingerprint(
        HlEnv::Mainnet,
        &live_scope,
        &live_acct,
        &intent,
        &ord,
        Some(&builder),
    )?;
    let live_app = hl_approval(&intent, &live_fp)?;
    let live_guard = HlWriteGuard {
        policy: &live_policy,
        approval: &live_app,
        intent_key: &intent,
        scope: &live_scope,
        account: &live_acct,
        catalog: &live_cat,
    };
    let c_mainnet = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Mainnet, live_acct.clone(), "agent-key-1")
            .with_feature_gate(testnet_write_gate())
            .with_builder(builder)
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;
    assert_eq!(
        rt.block_on(c_mainnet.submit_order(&live_guard, &ord, &ledger, &clock, dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::LiveModeForbidden)
    );

    assert_eq!(ledger.claim_calls(), 0);
    let seen = server.finish()?;
    assert!(seen.iter().all(|r| r.path == "/info"));
    Ok(())
}

#[test]
fn fail_closed_min_notional_and_leverage_rejections_emit_zero_http() -> TestResult {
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
    let client = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_feature_gate(testnet_write_gate())
            .with_builder(builder.clone())
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;

    let tiny = btc_order(HlEnv::Testnet, "0.0001", "47625", false, true, "0")?;
    let tiny_fp = hl_order_fingerprint(
        HlEnv::Testnet,
        &scope,
        &acct,
        &intent,
        &tiny,
        Some(&builder),
    )?;
    let tiny_app = hl_approval(&intent, &tiny_fp)?;
    let tiny_guard = HlWriteGuard {
        policy: &policy,
        approval: &tiny_app,
        intent_key: &intent,
        scope: &scope,
        account: &acct,
        catalog: &catalog,
    };
    assert_eq!(
        rt.block_on(client.submit_order(&tiny_guard, &tiny, &ledger, &clock, dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::MinNotionalViolation)
    );

    let high_lev = btc_order(HlEnv::Testnet, "0.01", "47625", false, true, "9800")?;
    let lev_fp = hl_order_fingerprint(
        HlEnv::Testnet,
        &scope,
        &acct,
        &intent,
        &high_lev,
        Some(&builder),
    )?;
    let lev_app = hl_approval(&intent, &lev_fp)?;
    let lev_guard = HlWriteGuard {
        policy: &policy,
        approval: &lev_app,
        intent_key: &intent,
        scope: &scope,
        account: &acct,
        catalog: &catalog,
    };
    assert_eq!(
        rt.block_on(client.submit_order(&lev_guard, &high_lev, &ledger, &clock, dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::LeverageLimitExceeded)
    );
    let seen = server.finish()?;
    assert!(seen.iter().all(|r| r.path == "/info"));
    Ok(())
}

mod audit_catalog_cloid_tests {
    use std::sync::Arc;

    use quantus_connector::{
        hl_order_fingerprint, hl_reference_specs, HlEnv, HlErrorKind, HlExposureTracker,
        HlFeatureGate, HlGrouping, HlNewOrderRequest, HlOrderClient, HlOrderClientConfig,
        HlOrderTypeSpec, HlTimeInForce, HlWriteGuard, Mode, OrderSide,
    };
    use tokio::runtime::Builder;

    use crate::{
        mock_server::{HlTestLedger, MockHlReply, MockHlServer},
        support::{
            dec, fetch_hl_catalog, hl_account, hl_approval, hl_exposure, hl_intent, hl_isolated,
            hl_market_ref, hl_policy, hl_scope, sample_meta_and_ctxs_fixture, test_builder,
            test_clock, test_deadline, test_signer, TestResult, TEST_USER_ADDR,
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
    fn p1_07_catalog_asset_mismatch_and_cloid_override_binding() -> TestResult {
        let server = MockHlServer::start(vec![MockHlReply::ok(sample_meta_and_ctxs_fixture())])?;
        let rt = Builder::new_current_thread().enable_all().build()?;
        let (clock, dl, ledger) = (test_clock()?, test_deadline()?, HlTestLedger::new());
        let (scope, acct, builder, policy) = (
            hl_scope(Mode::Demo),
            hl_account(HlEnv::Testnet, None)?,
            test_builder(HlEnv::Testnet, 10)?,
            hl_policy(Mode::Demo, "50000")?,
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

        let intent = hl_intent("BTC", OrderSide::Buy, 1);
        let mut bad_asset = make_order(OrderSide::Buy, "0.01", "50000", "50000", None)?;
        bad_asset.spec.asset_index = 1;
        let fp_bad = hl_order_fingerprint(
            HlEnv::Testnet,
            &scope,
            &acct,
            &intent,
            &bad_asset,
            Some(&builder),
        )?;
        let app_bad = hl_approval(&intent, &fp_bad)?;
        let guard_bad = HlWriteGuard {
            policy: &policy,
            approval: &app_bad,
            intent_key: &intent,
            scope: &scope,
            account: &acct,
            catalog: &catalog,
        };
        assert_eq!(
            rt.block_on(client.submit_order(&guard_bad, &bad_asset, &ledger, &clock, dl))
                .err()
                .map(|e| e.kind),
            Some(HlErrorKind::InvalidOrderSpec)
        );

        let o1 = make_order(
            OrderSide::Buy,
            "0.01",
            "50000",
            "50000",
            Some("0x00000000000000000000000000000011"),
        )?;
        let o2 = make_order(
            OrderSide::Buy,
            "0.01",
            "50000",
            "50000",
            Some("0x00000000000000000000000000000022"),
        )?;
        assert_ne!(
            hl_order_fingerprint(HlEnv::Testnet, &scope, &acct, &intent, &o1, Some(&builder))?,
            hl_order_fingerprint(HlEnv::Testnet, &scope, &acct, &intent, &o2, Some(&builder))?
        );
        assert!(server.finish()?.iter().all(|r| r.path == "/info"));
        Ok(())
    }
}
