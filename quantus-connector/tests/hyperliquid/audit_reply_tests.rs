use std::sync::Arc;

use quantus_connector::{
    hl_order_fingerprint, hl_reference_specs, HlEnv, HlErrorKind, HlExchangeOrderStatus,
    HlExposureTracker, HlFeatureGate, HlGrouping, HlNewOrderRequest, HlOrderClient,
    HlOrderClientConfig, HlOrderSubmitOutcome, HlOrderTypeSpec, HlPerpCatalog, HlTimeInForce,
    HlWriteGuard, LedgerState, Mode, OrderLedgerPort, OrderSide,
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

fn write_gate() -> HlFeatureGate {
    HlFeatureGate::disabled()
        .with_adapter_enabled(true)
        .with_allow_real_orders(true)
}

fn btc_buy(size: &str, tif: HlTimeInForce) -> TestResult<HlNewOrderRequest> {
    let btc = hl_reference_specs().first().ok_or("missing BTC")?.clone();
    Ok(HlNewOrderRequest {
        spec: btc,
        side: OrderSide::Buy,
        size: dec(size)?,
        limit_px: dec("47625")?,
        market_ref: hl_market_ref(HlEnv::Testnet, "BTC", "47625")?,
        exposure: hl_exposure(HlEnv::Testnet, "10000", "0", "0", "0")?,
        margin_mode: Some(hl_isolated(HlEnv::Testnet, TEST_USER_ADDR, "BTC")?),
        order_type: HlOrderTypeSpec::Limit { tif },
        reduce_only: false,
        grouping: HlGrouping::Na,
        cloid_override: None,
        attach_builder: true,
    })
}

fn submit_one(
    rt: &tokio::runtime::Runtime,
    client: &HlOrderClient<
        quantus_connector::HlK256Signer<quantus_connector::InMemoryHlSignerKeyStore>,
    >,
    catalog: &HlPerpCatalog,
    ledger: &HlTestLedger,
    leg: u32,
    tif: HlTimeInForce,
) -> TestResult<HlOrderSubmitOutcome> {
    let (clock, dl) = (test_clock()?, test_deadline()?);
    let (scope, acct, builder, policy) = (
        hl_scope(Mode::Demo),
        hl_account(HlEnv::Testnet, None)?,
        test_builder(HlEnv::Testnet, 10)?,
        hl_policy(Mode::Demo, "50000")?,
    );
    let ord = btc_buy("0.01", tif)?;
    let intent = hl_intent("BTC", OrderSide::Buy, leg);
    let fp = hl_order_fingerprint(HlEnv::Testnet, &scope, &acct, &intent, &ord, Some(&builder))?;
    let app = hl_approval(&intent, &fp)?;
    let guard = HlWriteGuard {
        policy: &policy,
        approval: &app,
        intent_key: &intent,
        scope: &scope,
        account: &acct,
        catalog,
    };
    Ok(rt.block_on(client.submit_order(&guard, &ord, ledger, &clock, dl))?)
}

#[test]
fn ambiguous_malformed_replies_become_pending_reconcile_not_rejected() -> TestResult {
    let replies = vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::ok(json!({})),
        MockHlReply::ok(json!({
            "status": "ok",
            "response": { "type": "order", "data": { "statuses": [{ "error": null }] } }
        })),
        MockHlReply::ok(json!({
            "status": "ok",
            "response": { "type": "order", "data": { "statuses": [
                { "filled": { "totalSz": "2", "avgPx": "-1", "oid": 99 } },
                { "error": "boom" }
            ] } }
        })),
        MockHlReply::ok(json!({
            "status": "ok",
            "response": { "type": "order", "data": { "statuses": [{
                "resting": { "oid": 100, "cloid": "0xffffffffffffffffffffffffffffffff" }
            }] } }
        })),
    ];
    let server = MockHlServer::start(replies)?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let catalog = fetch_hl_catalog(&rt, &server.origin, HlEnv::Testnet, &test_clock()?)?;
    let client = HlOrderClient::new(
        HlOrderClientConfig::new(
            HlEnv::Testnet,
            hl_account(HlEnv::Testnet, None)?,
            "agent-key-1",
        )
        .with_feature_gate(write_gate())
        .with_builder(test_builder(HlEnv::Testnet, 10)?)
        .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
        .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;
    for leg in 1..=4_u32 {
        let ledger = HlTestLedger::new();
        let out = submit_one(&rt, &client, &catalog, &ledger, leg, HlTimeInForce::Gtc)?;
        match out {
            HlOrderSubmitOutcome::Dispatched { status, record, .. } => {
                assert!(matches!(
                    status,
                    HlExchangeOrderStatus::PendingReconcile { .. }
                ));
                assert!(matches!(record.state, LedgerState::Unknown { .. }));
            }
            other @ (HlOrderSubmitOutcome::NotSent { .. }
            | HlOrderSubmitOutcome::PersistenceUncertain { .. }
            | HlOrderSubmitOutcome::IdempotentReplay { .. }) => {
                return Err(format!("leg {leg} unexpected: {other:?}").into());
            }
        }
    }
    assert_eq!(server.finish()?.len(), 5);
    Ok(())
}

#[test]
fn partial_ioc_fill_and_well_formed_rejection_classified_precisely() -> TestResult {
    let replies = vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::ok(json!({
            "status": "ok",
            "response": { "type": "order", "data": { "statuses": [{
                "filled": { "totalSz": "0.004", "avgPx": "47625", "oid": 101 }
            }] } }
        })),
        MockHlReply::ok(json!({
            "status": "ok",
            "response": { "type": "order", "data": { "statuses": [{ "error": "Insufficient margin" }] } }
        })),
    ];
    let server = MockHlServer::start(replies)?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let catalog = fetch_hl_catalog(&rt, &server.origin, HlEnv::Testnet, &test_clock()?)?;
    let client = HlOrderClient::new(
        HlOrderClientConfig::new(
            HlEnv::Testnet,
            hl_account(HlEnv::Testnet, None)?,
            "agent-key-1",
        )
        .with_feature_gate(write_gate())
        .with_builder(test_builder(HlEnv::Testnet, 10)?)
        .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
        .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;
    let out1 = submit_one(
        &rt,
        &client,
        &catalog,
        &HlTestLedger::new(),
        5,
        HlTimeInForce::Ioc,
    )?;
    assert!(matches!(
        out1,
        HlOrderSubmitOutcome::Dispatched {
            status: HlExchangeOrderStatus::Filled { partial: true, .. },
            ..
        }
    ));
    let out2 = submit_one(
        &rt,
        &client,
        &catalog,
        &HlTestLedger::new(),
        6,
        HlTimeInForce::Ioc,
    )?;
    assert!(matches!(
        out2,
        HlOrderSubmitOutcome::Dispatched {
            status: HlExchangeOrderStatus::Rejected { .. },
            ref record,
            ..
        } if matches!(record.state, LedgerState::Rejected { .. })
    ));
    assert_eq!(server.finish()?.len(), 3);
    Ok(())
}

#[test]
fn missing_key_never_strands_ledger_and_commit_failure_surfaces_uncertain() -> TestResult {
    let server = MockHlServer::start(vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::ok(json!({
            "status": "ok",
            "response": { "type": "order", "data": { "statuses": [{ "resting": { "oid": 701 } }] } }
        })),
        MockHlReply::ok(json!({
            "status": "ok",
            "response": { "type": "order", "data": { "statuses": [{ "resting": { "oid": 702 } }] } }
        })),
    ])?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let catalog = fetch_hl_catalog(&rt, &server.origin, HlEnv::Testnet, &test_clock()?)?;
    let ledger = HlTestLedger::new();
    let acct = hl_account(HlEnv::Testnet, None)?;
    let builder = test_builder(HlEnv::Testnet, 10)?;

    let bad_client = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "missing-key-ref")
            .with_feature_gate(write_gate())
            .with_builder(builder.clone())
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;
    let err = submit_one(&rt, &bad_client, &catalog, &ledger, 1, HlTimeInForce::Gtc).err();
    assert!(err.is_some_and(|e| e.to_string().contains(HlErrorKind::SignatureError.as_tag())));
    assert_eq!(ledger.claim_calls(), 0);
    assert!(rt
        .block_on(ledger.load_record(&hl_intent("BTC", OrderSide::Buy, 1)))?
        .is_none());

    let ok_client = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct, "agent-key-1")
            .with_feature_gate(write_gate())
            .with_builder(builder)
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;
    assert!(matches!(
        submit_one(&rt, &ok_client, &catalog, &ledger, 1, HlTimeInForce::Gtc)?,
        HlOrderSubmitOutcome::Dispatched { .. }
    ));

    ledger.fail_next_record_outcome();
    let res2 = submit_one(&rt, &ok_client, &catalog, &ledger, 2, HlTimeInForce::Gtc)?;
    assert!(matches!(
        res2,
        HlOrderSubmitOutcome::PersistenceUncertain {
            requires_reconcile: true,
            venue_status: HlExchangeOrderStatus::Resting { oid: 702, .. },
            ..
        }
    ));
    assert_eq!(server.finish()?.len(), 3);
    Ok(())
}
