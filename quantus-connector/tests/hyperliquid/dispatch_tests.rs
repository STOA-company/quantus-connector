use std::{sync::Arc, time::Duration};

use qb_types::{
    time::{Deadline, FixedClock},
    Qty,
};
use quantus_connector::{
    hl_action_hash, hl_cancel_fingerprint, hl_order_fingerprint, hl_phantom_agent_digest,
    hl_reference_specs, HlCancelRequest, HlCancelSubmitOutcome, HlEnv, HlError, HlErrorKind,
    HlExchangeOrderStatus, HlExposureTracker, HlFeatureGate, HlGrouping, HlNewOrderRequest,
    HlNoncePool, HlOrderClient, HlOrderClientConfig, HlOrderSubmitOutcome, HlOrderTypeSpec,
    HlSignedDigest, HlSignerPort, HlTimeInForce, HlTypedL1Action, HlWriteGuard, LedgerState, Mode,
    OrderSide,
};
use serde_json::json;
use tokio::runtime::Builder;

use crate::{
    mock_server::{HlTestLedger, MockHlReply, MockHlServer},
    support::{
        dec, fetch_hl_catalog, hl_account, hl_approval, hl_exposure, hl_intent, hl_isolated,
        hl_market_ref, hl_policy, hl_scope, instant_at, sample_meta_and_ctxs_fixture, test_builder,
        test_clock, test_deadline, test_signer, TestResult, NOW_SECS, TEST_USER_ADDR,
    },
};

fn write_gate() -> HlFeatureGate {
    HlFeatureGate::disabled()
        .with_adapter_enabled(true)
        .with_allow_real_orders(true)
}

fn btc_order(env: HlEnv, tif: HlTimeInForce) -> TestResult<HlNewOrderRequest> {
    let btc = hl_reference_specs().first().ok_or("missing BTC")?.clone();
    Ok(HlNewOrderRequest {
        spec: btc,
        side: OrderSide::Buy,
        size: dec("0.01")?,
        limit_px: dec("50000")?,
        market_ref: hl_market_ref(env, "BTC", "50000")?,
        exposure: hl_exposure(env, "10000", "0", "0", "0")?,
        margin_mode: Some(hl_isolated(env, TEST_USER_ADDR, "BTC")?),
        order_type: HlOrderTypeSpec::Limit { tif },
        reduce_only: false,
        grouping: HlGrouping::Na,
        cloid_override: None,
        attach_builder: true,
    })
}

/// Faulty custom signer that intentionally omits `expires_after` from the signed digest (B8 test).
struct OmittingExpirySigner<S: HlSignerPort>(S);

impl<S: HlSignerPort> HlSignerPort for OmittingExpirySigner<S> {
    fn sign_l1_action(
        &self,
        key_ref: &str,
        env: HlEnv,
        action: &HlTypedL1Action,
        vault_address: Option<&str>,
        nonce: u64,
        _expires_after: Option<u64>,
    ) -> Result<HlSignedDigest, HlError> {
        let (mp, _) = action.to_msgpack_and_json()?;
        let hash = hl_action_hash(&mp, vault_address, nonce, None)?;
        let digest = hl_phantom_agent_digest(hash, env);
        let mut signed = self
            .0
            .sign_l1_action(key_ref, env, action, vault_address, nonce, None)?;
        signed.digest = digest;
        Ok(signed)
    }

    fn sign_approve_builder_fee(
        &self,
        key_ref: &str,
        env: HlEnv,
        max_fee_rate: &str,
        builder_address: &str,
        nonce: u64,
    ) -> Result<HlSignedDigest, HlError> {
        self.0
            .sign_approve_builder_fee(key_ref, env, max_fee_rate, builder_address, nonce)
    }

    fn sign_approve_agent(
        &self,
        key_ref: &str,
        env: HlEnv,
        agent_address: &str,
        agent_name: &str,
        nonce: u64,
    ) -> Result<HlSignedDigest, HlError> {
        self.0
            .sign_approve_agent(key_ref, env, agent_address, agent_name, nonce)
    }
}

#[test]
fn b8_b10_mismatched_signer_digest_and_zero_deadline_never_claim_or_freeze() -> TestResult {
    let server = MockHlServer::start(vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::ok(json!({
            "status": "ok",
            "response": { "type": "order", "data": { "statuses": [{
                "filled": { "totalSz": "0.01", "avgPx": "50000", "oid": 301 }
            }] } }
        })),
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
    let ord = btc_order(HlEnv::Testnet, HlTimeInForce::Ioc)?;
    let i1 = hl_intent("BTC", OrderSide::Buy, 1);
    let fp1 = hl_order_fingerprint(HlEnv::Testnet, &scope, &acct, &i1, &ord, Some(&builder))?;
    let app1 = hl_approval(&i1, &fp1)?;
    let g1 = HlWriteGuard {
        policy: &policy,
        approval: &app1,
        intent_key: &i1,
        scope: &scope,
        account: &acct,
        catalog: &catalog,
    };

    // B8: custom signer omitting expiresAfter -> SignatureError, 0 ledger claims, 0 HTTP sends!
    let bad_signer_client = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_feature_gate(write_gate())
            .with_builder(builder.clone())
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        OmittingExpirySigner(test_signer(false)?),
    )?;
    assert_eq!(
        rt.block_on(bad_signer_client.submit_order(&g1, &ord, &ledger, &clock, dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::SignatureError)
    );
    assert_eq!(ledger.claim_calls(), 0);

    // B10: Deadline::after(Duration::ZERO) fails BEFORE claim (0 claims, account NOT frozen; next intent succeeds!)
    let good_client = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_feature_gate(write_gate())
            .with_builder(builder.clone())
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;
    let zero_dl = Deadline::after(Duration::ZERO).ok_or("zero deadline")?;
    assert_eq!(
        rt.block_on(good_client.submit_order(&g1, &ord, &ledger, &clock, zero_dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::HttpError)
    );
    assert_eq!(ledger.claim_calls(), 0);
    assert!(!ledger.is_account_frozen("acct-hl-01"));

    // Subsequent intent with valid deadline succeeds cleanly!
    let i2 = hl_intent("BTC", OrderSide::Buy, 2);
    let fp2 = hl_order_fingerprint(HlEnv::Testnet, &scope, &acct, &i2, &ord, Some(&builder))?;
    let app2 = hl_approval(&i2, &fp2)?;
    let g2 = HlWriteGuard {
        policy: &policy,
        approval: &app2,
        intent_key: &i2,
        scope: &scope,
        account: &acct,
        catalog: &catalog,
    };
    let ok2 = rt.block_on(good_client.submit_order(&g2, &ord, &ledger, &clock, dl))?;
    assert!(matches!(ok2, HlOrderSubmitOutcome::Dispatched { .. }));
    assert_eq!(server.finish()?.len(), 2);
    Ok(())
}

#[test]
fn b9_duplicate_statuses_json_key_and_ioc_resting_become_unknown_not_final() -> TestResult {
    let dup_json = r#"{"status":"ok","response":{"type":"order","data":{"statuses":[{"filled":{"totalSz":"0.01","avgPx":"50000","oid":81}}],"statuses":[{"error":"late error"}]}}}"#;
    let ioc_resting = json!({
        "status": "ok",
        "response": { "type": "order", "data": { "statuses": [{ "resting": { "oid": 82 } }] } }
    });
    let server = MockHlServer::start(vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::raw_ok(dup_json),
        MockHlReply::ok(ioc_resting),
    ])?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, dl) = (test_clock()?, test_deadline()?);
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
    let ord = btc_order(HlEnv::Testnet, HlTimeInForce::Ioc)?;
    for leg in 1..=2_u32 {
        let ledger = HlTestLedger::new();
        let intent = hl_intent("BTC", OrderSide::Buy, leg);
        let fp =
            hl_order_fingerprint(HlEnv::Testnet, &scope, &acct, &intent, &ord, Some(&builder))?;
        let app = hl_approval(&intent, &fp)?;
        let guard = HlWriteGuard {
            policy: &policy,
            approval: &app,
            intent_key: &intent,
            scope: &scope,
            account: &acct,
            catalog: &catalog,
        };
        let out = rt.block_on(client.submit_order(&guard, &ord, &ledger, &clock, dl))?;
        assert!(matches!(
            out,
            HlOrderSubmitOutcome::Dispatched {
                status: HlExchangeOrderStatus::PendingReconcile { .. },
                ref record,
                ..
            } if matches!(record.state, LedgerState::Unknown { .. })
        ));
    }
    assert_eq!(server.finish()?.len(), 3);
    Ok(())
}

#[test]
fn b1_b7_cancel_parent_validation_and_durable_nonce_survives_restart_clock_rollback() -> TestResult
{
    let server = MockHlServer::start_rejecting_duplicate_nonces(vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::ok(json!({
            "status": "ok",
            "response": { "type": "order", "data": { "statuses": [{ "resting": { "oid": 401 } }] } }
        })),
        MockHlReply::ok(json!({
            "status": "ok",
            "response": { "type": "cancel", "data": { "statuses": ["success"] } }
        })),
    ])?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (dl, ledger) = (test_deadline()?, HlTestLedger::new());
    let ts_base = instant_at(NOW_SECS - 20)?;
    let catalog = fetch_hl_catalog(&rt, &server.origin, HlEnv::Testnet, &FixedClock(ts_base))?;
    let (scope, acct, policy, builder) = (
        hl_scope(Mode::Demo),
        hl_account(HlEnv::Testnet, None)?,
        hl_policy(Mode::Demo, "50000")?,
        test_builder(HlEnv::Testnet, 10)?,
    );
    // Client 1 with fresh in-memory pool issues order at NOW_SECS -> persists nonce floor in ledger
    let c1 = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_feature_gate(write_gate())
            .with_builder(builder.clone())
            .with_nonce_pool(Arc::new(HlNoncePool::new()))
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;
    let ord = btc_order(HlEnv::Testnet, HlTimeInForce::Gtc)?;
    let parent_key = hl_intent("BTC", OrderSide::Buy, 1);
    let fp1 = hl_order_fingerprint(
        HlEnv::Testnet,
        &scope,
        &acct,
        &parent_key,
        &ord,
        Some(&builder),
    )?;
    let a1 = hl_approval(&parent_key, &fp1)?;
    let g1 = HlWriteGuard {
        policy: &policy,
        approval: &a1,
        intent_key: &parent_key,
        scope: &scope,
        account: &acct,
        catalog: &catalog,
    };
    let HlOrderSubmitOutcome::Dispatched { nonce: n1, .. } =
        rt.block_on(c1.submit_order(&g1, &ord, &ledger, &test_clock()?, dl))?
    else {
        return Err("expected Dispatched".into());
    };
    drop(c1);

    assert_b1_b7_after_restart(
        &server.origin,
        &rt,
        &ledger,
        dl,
        ts_base,
        n1,
        (&parent_key, &scope, &acct, &policy, &catalog, builder),
    )?;
    assert_eq!(server.finish()?.len(), 3);
    Ok(())
}

type B1B7Ctx<'a> = (
    &'a quantus_connector::IntentKey,
    &'a quantus_connector::Scope,
    &'a quantus_connector::HlAccountBinding,
    &'a quantus_connector::PolicySnapshot,
    &'a quantus_connector::HlPerpCatalog,
    quantus_connector::HlBuilderConfig,
);

fn assert_b1_b7_after_restart(
    origin: &str,
    rt: &tokio::runtime::Runtime,
    ledger: &HlTestLedger,
    dl: qb_types::time::Deadline,
    ts_base: qb_types::time::UtcInstant,
    n1: u64,
    (parent_key, scope, acct, policy, catalog, builder): B1B7Ctx<'_>,
) -> TestResult {
    // Simulate process restart (brand-new client + brand-new empty HlNoncePool) with clock rolled back -10s!
    let mut b_old = builder;
    if let Some(ref mut ev) = b_old.approval_evidence {
        ev.observed_at = ts_base;
    }
    let c2 = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_feature_gate(write_gate())
            .with_builder(b_old)
            .with_nonce_pool(Arc::new(HlNoncePool::new()))
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(origin),
        test_signer(false)?,
    )?;
    // B1: zero cancel_qty rejected BEFORE ledger claim!
    let bad_c_key = hl_intent("BTC", OrderSide::Buy, 99);
    let bad_c = HlCancelRequest {
        parent_intent_key: parent_key.clone(),
        full_remaining_qty: Qty::parse("0")?,
        asset_index: 0,
        coin: "BTC".to_owned(),
        oid: 401,
    };
    let bad_fp = hl_cancel_fingerprint(HlEnv::Testnet, scope, acct, &bad_c_key, &bad_c)?;
    let mut bad_app = hl_approval(&bad_c_key, &bad_fp)?;
    bad_app.approved_at = ts_base;
    let g_bad = HlWriteGuard {
        policy,
        approval: &bad_app,
        intent_key: &bad_c_key,
        scope,
        account: acct,
        catalog,
    };
    assert!(rt
        .block_on(c2.cancel_order(
            &g_bad,
            &bad_c,
            ledger,
            &FixedClock(instant_at(NOW_SECS - 10)?),
            dl
        ))
        .is_err());

    // Valid cancel under rolled-back clock STILL gets durable nonce n2 == n1 + 1 > n1!
    let ok_c_key = hl_intent("BTC", OrderSide::Buy, 100);
    let ok_c = HlCancelRequest {
        parent_intent_key: parent_key.clone(),
        full_remaining_qty: Qty::parse("0.01")?,
        asset_index: 0,
        coin: "BTC".to_owned(),
        oid: 401,
    };
    let ok_fp = hl_cancel_fingerprint(HlEnv::Testnet, scope, acct, &ok_c_key, &ok_c)?;
    let mut ok_app = hl_approval(&ok_c_key, &ok_fp)?;
    ok_app.approved_at = ts_base;
    let g_ok = HlWriteGuard {
        policy,
        approval: &ok_app,
        intent_key: &ok_c_key,
        scope,
        account: acct,
        catalog,
    };
    let HlCancelSubmitOutcome::Accepted { nonce: n2, .. } = rt.block_on(c2.cancel_order(
        &g_ok,
        &ok_c,
        ledger,
        &FixedClock(instant_at(NOW_SECS - 10)?),
        dl,
    ))?
    else {
        return Err("expected cancel Accepted".into());
    };
    assert_eq!(n2, n1 + 1);

    Ok(())
}
