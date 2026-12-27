use std::{collections::BTreeMap, sync::Arc};

use qb_types::time::FixedClock;
use quantus_connector::{
    hl_order_fingerprint, hl_reference_specs, HlBuilderApprovalEvidence, HlBuilderConfig, HlEnv,
    HlErrorKind, HlExposureEvidence, HlExposureTracker, HlFeatureGate, HlGrouping, HlMarginMode,
    HlMarginModeEvidence, HlMarketPriceRef, HlNewOrderRequest, HlOrderClient, HlOrderClientConfig,
    HlOrderSubmitOutcome, HlOrderTypeSpec, HlTimeInForce, HlWriteGuard, Mode, OrderSide,
};
use rust_decimal::Decimal;
use serde_json::json;
use tokio::runtime::Builder;

use crate::{
    mock_server::{HlTestLedger, MockHlReply, MockHlServer},
    support::{
        dec, fetch_hl_catalog, hl_account, hl_approval, hl_intent, hl_policy, hl_scope, instant_at,
        now_instant, sample_meta_and_ctxs_fixture, test_builder, test_clock, test_deadline,
        test_signer, SequenceClock, TestResult, NOW_SECS, TEST_BUILDER_ADDR, TEST_USER_ADDR,
    },
};

const WALLET: &str = TEST_USER_ADDR;

fn write_gate() -> HlFeatureGate {
    HlFeatureGate::disabled()
        .with_adapter_enabled(true)
        .with_allow_real_orders(true)
}

fn btc_1k_order(
    env: HlEnv,
    acct_id: &str,
    observed_secs: i64,
    size: &str,
    px: &str,
    reduce_only: bool,
    cur_pos: &str,
) -> TestResult<HlNewOrderRequest> {
    let ts = instant_at(observed_secs)?;
    let btc = hl_reference_specs().first().ok_or("missing BTC")?.clone();
    Ok(HlNewOrderRequest {
        spec: btc,
        side: if reduce_only {
            OrderSide::Sell
        } else {
            OrderSide::Buy
        },
        size: dec(size)?,
        limit_px: dec(px)?,
        market_ref: HlMarketPriceRef::new(env, "BTC", dec(px)?, ts)?,
        exposure: HlExposureEvidence {
            env,
            account_id: acct_id.to_owned(),
            trading_user_address: WALLET.to_owned(),
            coin: "BTC".to_owned(),
            equity_usd: dec("1000")?,
            current_gross_notional_usd: Decimal::ZERO,
            current_coin_position_sz: dec(cur_pos)?,
            open_orders_notional_usd: Decimal::ZERO,
            reduce_only_open_sz: BTreeMap::new(),
            observed_at: ts,
            exchange_time_ms: u64::try_from(observed_secs)? * 1_000,
        },
        margin_mode: Some(HlMarginModeEvidence::new(
            env,
            WALLET,
            "BTC",
            HlMarginMode::Isolated,
            1,
            ts,
        )?),
        order_type: HlOrderTypeSpec::Limit {
            tif: HlTimeInForce::Ioc,
        },
        reduce_only,
        grouping: HlGrouping::Na,
        cloid_override: None,
        attach_builder: true,
    })
}

#[test]
fn b5_b6_n1_n2_origin_bound_catalog_pre_send_evidence_expiry_and_reduce_only_floor() -> TestResult {
    let s1 = MockHlServer::start(vec![MockHlReply::ok(sample_meta_and_ctxs_fixture())])?;
    let s2 = MockHlServer::start(b5_b6_s2_replies())?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (dl, ledger) = (test_deadline()?, HlTestLedger::new());
    let (scope, acct, policy, builder) = (
        hl_scope(Mode::Demo),
        hl_account(HlEnv::Testnet, None)?,
        hl_policy(Mode::Demo, "50000")?,
        test_builder(HlEnv::Testnet, 10)?,
    );
    // B5: catalog fetched from s1 MUST be rejected by client bound to s2!
    let cat_s1 = fetch_hl_catalog(&rt, &s1.origin, HlEnv::Testnet, &test_clock()?)?;
    let cat_s2_299s = fetch_hl_catalog(
        &rt,
        &s2.origin,
        HlEnv::Testnet,
        &FixedClock(instant_at(NOW_SECS - 299)?),
    )?;
    let client = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_feature_gate(write_gate())
            .with_builder(builder.clone())
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&s2.origin),
        test_signer(false)?,
    )?;

    let ord59 = btc_1k_order(
        HlEnv::Testnet,
        "acct-hl-01",
        NOW_SECS - 59,
        "0.01",
        "50000",
        false,
        "0",
    )?;
    let i1 = hl_intent("BTC", OrderSide::Buy, 1);
    let fp1 = hl_order_fingerprint(HlEnv::Testnet, &scope, &acct, &i1, &ord59, Some(&builder))?;
    let app1 = hl_approval(&i1, &fp1)?;
    let g_wrong_origin = HlWriteGuard {
        policy: &policy,
        approval: &app1,
        intent_key: &i1,
        scope: &scope,
        account: &acct,
        catalog: &cat_s1,
    };
    assert_eq!(
        rt.block_on(client.submit_order(&g_wrong_origin, &ord59, &ledger, &test_clock()?, dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::InvalidOrderSpec)
    );

    // B6: 59s-old price/exposure + 299s-old catalog pass admission at NOW_SECS, then clock advances +2s
    // before send -> MUST abort before HTTP and record NotSent!
    let seq_clock = SequenceClock::from_unix_secs(&[NOW_SECS, NOW_SECS + 2])?;
    let g_exp = HlWriteGuard {
        policy: &policy,
        approval: &app1,
        intent_key: &i1,
        scope: &scope,
        account: &acct,
        catalog: &cat_s2_299s,
    };
    let out_exp = rt.block_on(client.submit_order(&g_exp, &ord59, &ledger, &seq_clock, dl))?;
    assert!(matches!(out_exp, HlOrderSubmitOutcome::NotSent { .. }));

    assert_n2_tiny_equity_and_n1_wrong_user(
        &rt,
        &client,
        &ledger,
        dl,
        (&scope, &acct, &policy, &builder, &cat_s2_299s),
    )?;
    assert_b6_reduce_only_floor(
        &rt,
        &client,
        &ledger,
        dl,
        (&scope, &acct, &policy, &builder, &cat_s2_299s),
    )?;
    assert_eq!(s1.finish()?.len(), 1);
    assert_eq!(s2.finish()?.len(), 2);
    Ok(())
}

#[test]
fn b7_live_mode_rejects_ledger_without_durable_nonce_support() -> TestResult {
    let server = MockHlServer::start(vec![MockHlReply::ok(sample_meta_and_ctxs_fixture())])?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, dl, ledger) = (test_clock()?, test_deadline()?, HlTestLedger::new());
    ledger.disable_durable_nonce();
    let catalog = fetch_hl_catalog(&rt, &server.origin, HlEnv::Mainnet, &clock)?;
    let (scope, acct, policy, builder) = (
        hl_scope(Mode::Live),
        hl_account(HlEnv::Mainnet, None)?,
        hl_policy(Mode::Live, "50000")?,
        test_builder(HlEnv::Mainnet, 10)?,
    );
    let client = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Mainnet, acct.clone(), "agent-key-1")
            .with_feature_gate(write_gate().with_allow_mainnet_live(true))
            .with_builder(builder.clone())
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;
    let ord = btc_1k_order(
        HlEnv::Mainnet,
        "acct-hl-01",
        NOW_SECS,
        "0.02",
        "50000",
        false,
        "0",
    )?;
    let i1 = hl_intent("BTC", OrderSide::Buy, 1);
    let fp1 = hl_order_fingerprint(HlEnv::Mainnet, &scope, &acct, &i1, &ord, Some(&builder))?;
    let a1 = hl_approval(&i1, &fp1)?;
    let g1 = HlWriteGuard {
        policy: &policy,
        approval: &a1,
        intent_key: &i1,
        scope: &scope,
        account: &acct,
        catalog: &catalog,
    };
    assert_eq!(
        rt.block_on(client.submit_order(&g1, &ord, &ledger, &clock, dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::LiveModeForbidden)
    );
    assert_eq!(ledger.claim_calls(), 0);
    assert_eq!(server.finish()?.len(), 1);
    Ok(())
}

type EvCtx<'a> = (
    &'a quantus_connector::Scope,
    &'a quantus_connector::HlAccountBinding,
    &'a quantus_connector::PolicySnapshot,
    &'a HlBuilderConfig,
    &'a quantus_connector::HlPerpCatalog,
);

fn assert_n2_tiny_equity_and_n1_wrong_user(
    rt: &tokio::runtime::Runtime,
    client: &HlOrderClient<
        quantus_connector::HlK256Signer<quantus_connector::InMemoryHlSignerKeyStore>,
    >,
    ledger: &HlTestLedger,
    dl: qb_types::time::Deadline,
    (scope, acct, policy, builder, cat): EvCtx<'_>,
) -> TestResult {
    // N2: extreme 10^-28 equity in order gate returns LeverageLimitExceeded (zero panic!)
    let mut ord_tiny_eq = btc_1k_order(
        HlEnv::Testnet,
        "acct-hl-01",
        NOW_SECS,
        "0.01",
        "50000",
        false,
        "0",
    )?;
    ord_tiny_eq.exposure.equity_usd = Decimal::new(1, 28);
    let i_eq = hl_intent("BTC", OrderSide::Buy, 2);
    let fp_eq = hl_order_fingerprint(
        HlEnv::Testnet,
        scope,
        acct,
        &i_eq,
        &ord_tiny_eq,
        Some(builder),
    )?;
    let app_eq = hl_approval(&i_eq, &fp_eq)?;
    let g_eq = HlWriteGuard {
        policy,
        approval: &app_eq,
        intent_key: &i_eq,
        scope,
        account: acct,
        catalog: cat,
    };
    assert_eq!(
        rt.block_on(client.submit_order(&g_eq, &ord_tiny_eq, ledger, &test_clock()?, dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::LeverageLimitExceeded)
    );

    // N1: builder approval evidence belonging to a different user fails closed!
    let wrong_user_ev = HlBuilderApprovalEvidence::new(
        HlEnv::Testnet,
        "0x9999999999999999999999999999999999999999",
        TEST_BUILDER_ADDR,
        10,
        now_instant()?,
    )?;
    let bad_b =
        HlBuilderConfig::new(TEST_BUILDER_ADDR, 10)?.with_approval_evidence(wrong_user_ev)?;
    assert_eq!(
        bad_b
            .validate_for_context(HlEnv::Testnet, Mode::Live, TEST_USER_ADDR, now_instant()?)
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::BuilderNotConfigured)
    );
    Ok(())
}

fn assert_b6_reduce_only_floor(
    rt: &tokio::runtime::Runtime,
    client: &HlOrderClient<
        quantus_connector::HlK256Signer<quantus_connector::InMemoryHlSignerKeyStore>,
    >,
    ledger: &HlTestLedger,
    dl: qb_types::time::Deadline,
    (scope, acct, policy, builder, cat): EvCtx<'_>,
) -> TestResult {
    // B6 reduce-only $10 policy exception: partial $5 close of 0.002 BTC REJECTED; full $5 close of 0.0001 BTC ALLOWED!
    let partial_ro = btc_1k_order(
        HlEnv::Testnet,
        "acct-hl-01",
        NOW_SECS,
        "0.0001",
        "50000",
        true,
        "0.002",
    )?;
    let i_part = hl_intent("BTC", OrderSide::Sell, 3);
    let fp_part = hl_order_fingerprint(
        HlEnv::Testnet,
        scope,
        acct,
        &i_part,
        &partial_ro,
        Some(builder),
    )?;
    let app_part = hl_approval(&i_part, &fp_part)?;
    let g_part = HlWriteGuard {
        policy,
        approval: &app_part,
        intent_key: &i_part,
        scope,
        account: acct,
        catalog: cat,
    };
    assert_eq!(
        rt.block_on(client.submit_order(&g_part, &partial_ro, ledger, &test_clock()?, dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::MinNotionalViolation)
    );

    let full_ro = btc_1k_order(
        HlEnv::Testnet,
        "acct-hl-01",
        NOW_SECS,
        "0.0001",
        "50000",
        true,
        "0.0001",
    )?;
    let i_full = hl_intent("BTC", OrderSide::Sell, 4);
    let fp_full = hl_order_fingerprint(
        HlEnv::Testnet,
        scope,
        acct,
        &i_full,
        &full_ro,
        Some(builder),
    )?;
    let app_full = hl_approval(&i_full, &fp_full)?;
    let g_full = HlWriteGuard {
        policy,
        approval: &app_full,
        intent_key: &i_full,
        scope,
        account: acct,
        catalog: cat,
    };
    let out_full =
        rt.block_on(client.submit_order(&g_full, &full_ro, ledger, &test_clock()?, dl))?;
    assert!(matches!(out_full, HlOrderSubmitOutcome::Dispatched { .. }));

    Ok(())
}

fn b5_b6_s2_replies() -> Vec<MockHlReply> {
    vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::ok(json!({
            "status": "ok",
            "response": { "type": "order", "data": { "statuses": [{
                "filled": { "totalSz": "0.0001", "avgPx": "50000", "oid": 505 }
            }] } }
        })),
    ]
}
