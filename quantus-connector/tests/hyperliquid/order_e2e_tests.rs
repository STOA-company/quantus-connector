use std::sync::Arc;

use qb_types::{Observed, Qty};
use quantus_connector::{
    hl_action_hash, hl_build_order_action, hl_cancel_by_cloid_fingerprint, hl_cancel_fingerprint,
    hl_derive_cloid, hl_order_fingerprint, hl_phantom_agent_digest, hl_recover_signer_from_digest,
    hl_reference_specs, Broker, BrokerConfig, CancelLedgerPort, CancelLinkState, HlAccountBinding,
    HlCancelByCloidRequest, HlCancelRequest, HlCancelSubmitOutcome, HlConfig, HlEnv, HlErrorKind,
    HlExchangeOrderStatus, HlExposureTracker, HlFeatureGate, HlGrouping, HlNewOrderRequest,
    HlOrderClient, HlOrderClientConfig, HlOrderSubmitOutcome, HlOrderTypeSpec, HlOrderWire,
    HlPerpCatalog, HlReconcileTarget, HlSignature, HlTimeInForce, HlWriteGuard, Mode, OrderSide,
    ReconcileStatus,
};
use serde_json::json;
use tokio::runtime::Builder;

use crate::{
    mock_server::{HlTestLedger, MockHlReply, MockHlServer},
    support::{
        dec, fetch_hl_catalog, hl_account, hl_approval, hl_exposure, hl_intent, hl_isolated,
        hl_market_ref, hl_policy, hl_scope, sample_meta_and_ctxs_fixture, test_builder, test_clock,
        test_deadline, test_signer, TestResult, TEST_BUILDER_ADDR, TEST_USER_ADDR,
    },
};

fn btc_order(
    size: &str,
    price: &str,
    reduce_only: bool,
    attach_builder: bool,
) -> TestResult<HlNewOrderRequest> {
    let specs = hl_reference_specs();
    let btc = specs.first().ok_or("missing BTC spec")?.clone();
    Ok(HlNewOrderRequest {
        spec: btc,
        side: OrderSide::Buy,
        size: dec(size)?,
        limit_px: dec(price)?,
        market_ref: hl_market_ref(HlEnv::Testnet, "BTC", price)?,
        exposure: hl_exposure(HlEnv::Testnet, "10000", "0", "0", "0")?,
        margin_mode: Some(hl_isolated(HlEnv::Testnet, TEST_USER_ADDR, "BTC")?),
        order_type: HlOrderTypeSpec::Limit {
            tif: HlTimeInForce::Gtc,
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

fn e2e_mock_replies(expected_cloid: &str) -> Vec<MockHlReply> {
    vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::ok(json!({
            "status": "ok",
            "response": { "type": "order", "data": { "statuses": [{
                "resting": { "oid": 555_001, "cloid": expected_cloid }
            }] } }
        })),
        MockHlReply::ok(
            json!({ "status": "ok", "response": { "type": "cancel", "data": { "statuses": ["success"] } } }),
        ),
        MockHlReply::ok(
            json!({ "status": "ok", "response": { "type": "cancelByCloid", "data": { "statuses": ["success"] } } }),
        ),
        MockHlReply::ok(json!({
            "status": "order",
            "order": {
                "order": {
                    "coin": "BTC", "side": "B", "limitPx": "47625", "sz": "0",
                    "origSz": "0.01", "oid": 555_001, "timestamp": 1_763_769_600_000_u64,
                    "cloid": expected_cloid
                },
                "status": "filled", "statusTimestamp": 1_763_769_600_500_u64
            }
        })),
        MockHlReply::ok(json!([
            { "coin": "BTC", "px": "47625", "sz": "0.004", "side": "B", "time": 1_763_769_600_200_u64, "oid": 555_001, "tid": 8801, "fee": "0.066675", "feeToken": "USDC", "crossed": true, "closedPnl": "0", "hash": "0xfill1" },
            { "coin": "BTC", "px": "47625", "sz": "0.006", "side": "B", "time": 1_763_769_600_500_u64, "oid": 555_001, "tid": 8802, "fee": "0.100012", "feeToken": "USDC", "crossed": true, "closedPnl": "0", "hash": "0xfill2" }
        ])),
    ]
}

#[test]
fn order_submit_cloid_idempotency_cancel_and_reconcile_end_to_end() -> TestResult {
    let intent = hl_intent("BTC", OrderSide::Buy, 1);
    let expected_cloid = hl_derive_cloid(&intent)?;
    let server = MockHlServer::start_rejecting_duplicate_nonces(e2e_mock_replies(&expected_cloid))?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, dl, ledger) = (test_clock()?, test_deadline()?, HlTestLedger::new());
    let (scope, builder) = (hl_scope(Mode::Demo), test_builder(HlEnv::Testnet, 10)?);
    let acct = hl_account(HlEnv::Testnet, None)?;
    let catalog = fetch_hl_catalog(&rt, &server.origin, HlEnv::Testnet, &clock)?;
    let client = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_feature_gate(testnet_write_gate())
            .with_builder(builder.clone())
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;

    let e2e = E2eCtx {
        rt: &rt,
        client: &client,
        acct: &acct,
        catalog: &catalog,
        ledger: &ledger,
        clock: &clock,
        dl,
        builder: &builder,
    };
    let (nonce, exp_after, original_order) = run_submit_and_idempotency(&e2e)?;
    let (c1_key, c2_key) = run_cancels(&e2e, &intent, &expected_cloid)?;

    verify_reconcile_and_wire_sig(
        ReconcileVerifyCtx {
            rt: &rt,
            scope: &scope,
            acct: &acct,
            intent: &intent,
            original_order: &original_order,
            cancel_keys: &[c1_key, c2_key],
            ledger: &ledger,
            clock: &clock,
            dl,
            nonce,
            expires_after: exp_after,
            expected_cloid: &expected_cloid,
            builder: &builder,
        },
        server,
    )
}

struct E2eCtx<'a> {
    rt: &'a tokio::runtime::Runtime,
    client: &'a HlOrderClient<
        quantus_connector::HlK256Signer<quantus_connector::InMemoryHlSignerKeyStore>,
    >,
    acct: &'a HlAccountBinding,
    catalog: &'a HlPerpCatalog,
    ledger: &'a HlTestLedger,
    clock: &'a qb_types::time::FixedClock,
    dl: qb_types::time::Deadline,
    builder: &'a quantus_connector::HlBuilderConfig,
}

fn run_submit_and_idempotency(c: &E2eCtx<'_>) -> TestResult<(u64, u64, HlNewOrderRequest)> {
    let (rt, client, acct, catalog, ledger, clock, dl, builder) = (
        c.rt, c.client, c.acct, c.catalog, c.ledger, c.clock, c.dl, c.builder,
    );
    let (scope, intent, policy) = (
        hl_scope(Mode::Demo),
        hl_intent("BTC", OrderSide::Buy, 1),
        hl_policy(Mode::Demo, "50000")?,
    );
    let order = btc_order("0.01", "47625", false, true)?;
    let expected_cloid = hl_derive_cloid(&intent)?;
    let fp = hl_order_fingerprint(HlEnv::Testnet, &scope, acct, &intent, &order, Some(builder))?;
    let approval = hl_approval(&intent, &fp)?;
    let guard = HlWriteGuard {
        policy: &policy,
        approval: &approval,
        intent_key: &intent,
        scope: &scope,
        account: acct,
        catalog,
    };

    let out1 = rt.block_on(client.submit_order(&guard, &order, ledger, clock, dl))?;
    let (nonce, expires_after) = match out1 {
        HlOrderSubmitOutcome::Dispatched {
            cloid,
            nonce,
            expires_after,
            status: HlExchangeOrderStatus::Resting { oid, .. },
            ..
        } => {
            assert_eq!(cloid, expected_cloid);
            assert_eq!(oid, 555_001);
            (nonce, expires_after)
        }
        other @ (HlOrderSubmitOutcome::Dispatched { .. }
        | HlOrderSubmitOutcome::NotSent { .. }
        | HlOrderSubmitOutcome::PersistenceUncertain { .. }
        | HlOrderSubmitOutcome::IdempotentReplay { .. }) => {
            return Err(format!("unexpected submit outcome: {other:?}").into());
        }
    };

    let out2 = rt.block_on(client.submit_order(&guard, &order, ledger, clock, dl))?;
    assert!(
        matches!(out2, HlOrderSubmitOutcome::IdempotentReplay { cloid, .. } if cloid == expected_cloid)
    );

    let alt_order = btc_order("0.02", "47625", false, true)?;
    let alt_fp = hl_order_fingerprint(
        HlEnv::Testnet,
        &scope,
        acct,
        &intent,
        &alt_order,
        Some(builder),
    )?;
    let alt_approval = hl_approval(&intent, &alt_fp)?;
    let alt_guard = HlWriteGuard {
        policy: &policy,
        approval: &alt_approval,
        intent_key: &intent,
        scope: &scope,
        account: acct,
        catalog,
    };
    assert_eq!(
        rt.block_on(client.submit_order(&alt_guard, &alt_order, ledger, clock, dl))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::IdempotencyConflict)
    );
    Ok((nonce, expires_after, order))
}

fn run_cancels(
    c: &E2eCtx<'_>,
    parent_key: &quantus_connector::IntentKey,
    expected_cloid: &str,
) -> TestResult<(quantus_connector::IntentKey, quantus_connector::IntentKey)> {
    let (rt, client, acct, catalog, ledger, clock, dl) =
        (c.rt, c.client, c.acct, c.catalog, c.ledger, c.clock, c.dl);
    let (scope, policy) = (hl_scope(Mode::Demo), hl_policy(Mode::Demo, "50000")?);
    let cancel_qty = Qty::parse("0.01")?;

    let cancel_intent = hl_intent("BTC", OrderSide::Buy, 101);
    let cancel_req = HlCancelRequest {
        parent_intent_key: parent_key.clone(),
        full_remaining_qty: cancel_qty.clone(),
        asset_index: 0,
        coin: "BTC".to_owned(),
        oid: 555_001,
    };
    let cancel_fp =
        hl_cancel_fingerprint(HlEnv::Testnet, &scope, acct, &cancel_intent, &cancel_req)?;
    let cancel_app = hl_approval(&cancel_intent, &cancel_fp)?;
    let cancel_guard = HlWriteGuard {
        policy: &policy,
        approval: &cancel_app,
        intent_key: &cancel_intent,
        scope: &scope,
        account: acct,
        catalog,
    };
    let c1 = rt.block_on(client.cancel_order(&cancel_guard, &cancel_req, ledger, clock, dl))?;
    assert!(matches!(c1, HlCancelSubmitOutcome::Accepted { .. }));

    let cloid_intent = hl_intent("BTC", OrderSide::Buy, 102);
    let cloid_req = HlCancelByCloidRequest {
        parent_intent_key: parent_key.clone(),
        full_remaining_qty: cancel_qty,
        asset_index: 0,
        coin: "BTC".to_owned(),
        cloid: expected_cloid.to_owned(),
    };
    let cloid_fp =
        hl_cancel_by_cloid_fingerprint(HlEnv::Testnet, &scope, acct, &cloid_intent, &cloid_req)?;
    let cloid_app = hl_approval(&cloid_intent, &cloid_fp)?;
    let cloid_guard = HlWriteGuard {
        policy: &policy,
        approval: &cloid_app,
        intent_key: &cloid_intent,
        scope: &scope,
        account: acct,
        catalog,
    };
    let c2 = rt.block_on(client.cancel_by_cloid(&cloid_guard, &cloid_req, ledger, clock, dl))?;
    assert!(matches!(c2, HlCancelSubmitOutcome::Accepted { .. }));
    Ok((cancel_intent, cloid_intent))
}

struct ReconcileVerifyCtx<'a> {
    rt: &'a tokio::runtime::Runtime,
    scope: &'a quantus_connector::Scope,
    acct: &'a HlAccountBinding,
    intent: &'a quantus_connector::IntentKey,
    original_order: &'a HlNewOrderRequest,
    cancel_keys: &'a [quantus_connector::IntentKey],
    ledger: &'a HlTestLedger,
    clock: &'a qb_types::time::FixedClock,
    dl: qb_types::time::Deadline,
    nonce: u64,
    expires_after: u64,
    expected_cloid: &'a str,
    builder: &'a quantus_connector::HlBuilderConfig,
}

fn verify_reconcile_and_wire_sig(ctx: ReconcileVerifyCtx<'_>, server: MockHlServer) -> TestResult {
    let broker_cfg = HlConfig::new(HlEnv::Testnet)
        .with_feature_gate(HlFeatureGate::read_only_enabled())
        .with_user_address(TEST_USER_ADDR)
        .with_base_url_override(&server.origin);
    let broker = Broker::read_only(BrokerConfig::new().with_hyperliquid(broker_cfg))?;
    let target = HlReconcileTarget {
        intent_key: ctx.intent.clone(),
        account: ctx.acct.clone(),
        original_request: ctx.original_order.clone(),
        builder: Some(ctx.builder.clone()),
        oid: Some(555_001),
    };
    let Observed::Known(snap) = ctx
        .rt
        .block_on(broker.hl_reconcile_order(ctx.scope, &target, ctx.ledger, ctx.clock, ctx.dl))?
    else {
        return Err("expected known reconcile snapshot".into());
    };
    assert_eq!(snap.status, ReconcileStatus::Closed);
    assert_eq!(snap.accepted_qty.value(), "0.01");
    assert_eq!(snap.cumulative_filled.value(), "0.01");
    assert_eq!(snap.confirmed_cancelled.value(), "0");
    assert_eq!(snap.open_remaining.value(), "0");
    assert_eq!(snap.fills.len(), 2);

    // Close linked cancels after parent filled to closed_zero -> SupersededParentClosed!
    for ck in ctx.cancel_keys {
        let closed_link = ctx.rt.block_on(ctx.ledger.close_cancel_parent_closed(ck))?;
        assert_eq!(
            closed_link.link_state,
            CancelLinkState::SupersededParentClosed
        );
    }

    let seen = server.finish()?;
    assert_eq!(seen.len(), 6);
    let first_exch = seen.get(1).ok_or("missing order request")?;
    assert_eq!(first_exch.path, "/exchange");
    assert_eq!(
        first_exch
            .body
            .pointer("/action/builder/b")
            .and_then(|v| v.as_str()),
        Some(TEST_BUILDER_ADDR)
    );
    assert_eq!(
        first_exch
            .body
            .pointer("/action/builder/f")
            .and_then(|v| v.as_u64()),
        Some(10)
    );
    assert_eq!(
        first_exch
            .body
            .pointer("/expiresAfter")
            .and_then(|v| v.as_u64()),
        Some(ctx.expires_after)
    );
    let n0 = seen
        .get(1)
        .and_then(|r| r.body.get("nonce"))
        .and_then(|v| v.as_u64())
        .ok_or("n0")?;
    let n1 = seen
        .get(2)
        .and_then(|r| r.body.get("nonce"))
        .and_then(|v| v.as_u64())
        .ok_or("n1")?;
    let n2 = seen
        .get(3)
        .and_then(|r| r.body.get("nonce"))
        .and_then(|v| v.as_u64())
        .ok_or("n2")?;
    assert!(n0 < n1 && n1 < n2);
    verify_captured_wire_sig(first_exch, &ctx)
}

fn verify_captured_wire_sig(
    first: &crate::mock_server::CapturedHlRequest,
    ctx: &ReconcileVerifyCtx<'_>,
) -> TestResult {
    let wire = HlOrderWire::build(
        0,
        true,
        dec("47625")?,
        dec("0.01")?,
        false,
        HlOrderTypeSpec::Limit {
            tif: HlTimeInForce::Gtc,
        },
        Some(ctx.expected_cloid),
    )?;
    let (mp, _) = hl_build_order_action(&[wire], HlGrouping::Na, Some(ctx.builder))?;
    let hash = hl_action_hash(&mp, None, ctx.nonce, Some(ctx.expires_after))?;
    let digest = hl_phantom_agent_digest(hash, HlEnv::Testnet);
    let sig: HlSignature = serde_json::from_value(
        first
            .body
            .get("signature")
            .cloned()
            .ok_or("missing signature")?,
    )?;
    assert_eq!(
        hl_recover_signer_from_digest(digest, &sig)?,
        "0x14791697260e4c9a71f18484c9f997b308e59325"
    );
    Ok(())
}
