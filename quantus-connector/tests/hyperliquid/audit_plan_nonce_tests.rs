use std::sync::Arc;

use qb_types::{time::FixedClock, Qty};
use quantus_connector::{
    hl_cancel_fingerprint, hl_order_fingerprint, hl_reference_specs, HlCancelRequest,
    HlCancelSubmitOutcome, HlEnv, HlExposureTracker, HlFeatureGate, HlGrouping, HlNewOrderRequest,
    HlOrderClient, HlOrderClientConfig, HlOrderSubmitOutcome, HlOrderTypeSpec, HlTimeInForce,
    HlWriteGuard, Mode, OrderSide,
};
use serde_json::json;
use tokio::runtime::Builder;

use crate::{
    mock_server::{HlTestLedger, MockHlReply, MockHlServer},
    support::{
        dec, fetch_hl_catalog, hl_account, hl_approval, hl_exposure, hl_intent, hl_isolated,
        hl_market_ref, hl_policy, hl_scope, instant_at, sample_meta_and_ctxs_fixture, test_builder,
        test_deadline, test_signer, SequenceClock, TestResult, NOW_SECS, TEST_USER_ADDR,
        TEST_VAULT_ADDR,
    },
};

#[test]
fn default_independent_master_and_vault_clients_share_signer_nonce_pool() -> TestResult {
    let replies = vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::ok(json!({
            "status": "ok",
            "response": { "type": "order", "data": { "statuses": [{ "resting": { "oid": 11 } }] } }
        })),
        MockHlReply::ok(
            json!({ "status": "ok", "response": { "type": "cancel", "data": { "statuses": ["success"] } } }),
        ),
    ];
    let server = MockHlServer::start_rejecting_duplicate_nonces(replies)?;
    let (acct_m, acct_v, builder) = (
        hl_account(HlEnv::Testnet, None)?,
        hl_account(HlEnv::Testnet, Some(TEST_VAULT_ADDR))?,
        test_builder(HlEnv::Testnet, 10)?,
    );
    let ts_old = instant_at(NOW_SECS - 10)?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let catalog = fetch_hl_catalog(&rt, &server.origin, HlEnv::Testnet, &FixedClock(ts_old))?;
    // Independently constructed default clients (NO manual nonce_pool injection!) share signer pool.
    let c1 = build_default_client(&acct_m, &builder, &server.origin)?;
    let clock = SequenceClock::from_unix_secs(&[NOW_SECS, NOW_SECS, NOW_SECS - 5, NOW_SECS - 5])?;
    let (dl, ledger) = (test_deadline()?, HlTestLedger::new());
    let (scope, policy) = (hl_scope(Mode::Demo), hl_policy(Mode::Demo, "50000")?);
    let ord = sample_btc_gtc_buy()?;
    let i1 = hl_intent("BTC", OrderSide::Buy, 1);
    let fp1 = hl_order_fingerprint(HlEnv::Testnet, &scope, &acct_m, &i1, &ord, Some(&builder))?;
    let a1 = hl_approval(&i1, &fp1)?;
    let g1 = HlWriteGuard {
        policy: &policy,
        approval: &a1,
        intent_key: &i1,
        scope: &scope,
        account: &acct_m,
        catalog: &catalog,
    };
    let HlOrderSubmitOutcome::Dispatched { nonce: n1, .. } =
        rt.block_on(c1.submit_order(&g1, &ord, &ledger, &clock, dl))?
    else {
        return Err("expected Dispatched".into());
    };

    let i2 = hl_intent("BTC", OrderSide::Buy, 2);
    let creq = HlCancelRequest {
        parent_intent_key: i1,
        full_remaining_qty: Qty::parse("0.01")?,
        asset_index: 0,
        coin: "BTC".to_owned(),
        oid: 11,
    };
    let fp2 = hl_cancel_fingerprint(HlEnv::Testnet, &scope, &acct_v, &i2, &creq)?;
    let mut a2 = hl_approval(&i2, &fp2)?;
    a2.approved_at = ts_old;
    let mut b2 = builder;
    if let Some(ref mut ev) = b2.approval_evidence {
        ev.observed_at = ts_old;
    }
    let c2 = build_default_client(&acct_v, &b2, &server.origin)?;
    let g2 = HlWriteGuard {
        policy: &policy,
        approval: &a2,
        intent_key: &i2,
        scope: &scope,
        account: &acct_v,
        catalog: &catalog,
    };
    let HlCancelSubmitOutcome::Accepted { nonce: n2, .. } =
        rt.block_on(c2.cancel_order(&g2, &creq, &ledger, &clock, dl))?
    else {
        return Err("expected Accepted".into());
    };
    assert!(n2 > n1);
    assert_eq!(server.finish()?.len(), 3);
    Ok(())
}

fn sample_btc_gtc_buy() -> TestResult<HlNewOrderRequest> {
    Ok(HlNewOrderRequest {
        spec: hl_reference_specs().first().ok_or("missing BTC")?.clone(),
        side: OrderSide::Buy,
        size: dec("0.01")?,
        limit_px: dec("47625")?,
        market_ref: hl_market_ref(HlEnv::Testnet, "BTC", "47625")?,
        exposure: hl_exposure(HlEnv::Testnet, "10000", "0", "0", "0")?,
        margin_mode: Some(hl_isolated(HlEnv::Testnet, TEST_USER_ADDR, "BTC")?),
        order_type: HlOrderTypeSpec::Limit {
            tif: HlTimeInForce::Gtc,
        },
        reduce_only: false,
        grouping: HlGrouping::Na,
        cloid_override: None,
        attach_builder: true,
    })
}

fn build_default_client(
    acct: &quantus_connector::HlAccountBinding,
    builder: &quantus_connector::HlBuilderConfig,
    origin: &str,
) -> TestResult<
    HlOrderClient<quantus_connector::HlK256Signer<quantus_connector::InMemoryHlSignerKeyStore>>,
> {
    let gate = HlFeatureGate::disabled()
        .with_adapter_enabled(true)
        .with_allow_real_orders(true);
    Ok(HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_feature_gate(gate)
            .with_builder(builder.clone())
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(origin),
        test_signer(false)?,
    )?)
}
