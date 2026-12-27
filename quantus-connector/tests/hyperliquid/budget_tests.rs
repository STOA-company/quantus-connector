use std::{collections::BTreeMap, sync::Arc};

use quantus_connector::{
    hl_order_fingerprint, hl_reference_specs, HlAccountBinding, HlBuilderApprovalEvidence, HlEnv,
    HlErrorKind, HlExposureEvidence, HlExposureTracker, HlFeatureGate, HlGrouping, HlMarginMode,
    HlMarginModeEvidence, HlMarketPriceRef, HlNewOrderRequest, HlOrderClient, HlOrderClientConfig,
    HlOrderSubmitOutcome, HlOrderTypeSpec, HlOrderWire, HlSignerPort, HlTimeInForce,
    HlTypedL1Action, HlWriteGuard, Mode, OrderSide,
};
use rust_decimal::Decimal;
use serde_json::json;
use tokio::runtime::Builder;

use crate::{
    mock_server::{HlTestLedger, MockHlReply, MockHlServer},
    support::{
        dec, fetch_hl_catalog, hl_approval, hl_intent, hl_policy, hl_scope, instant_at,
        now_instant, sample_meta_and_ctxs_fixture, test_builder, test_clock, test_deadline,
        test_signer, TestResult, HL_SDK_TEST_ADDR, NOW_SECS, TEST_BUILDER_ADDR,
    },
};

const WALLET: &str = "0x5555555555555555555555555555555555555555";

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
fn b3_two_approved_orders_cannot_double_spend_same_1x_budget_sequential_or_concurrent() -> TestResult
{
    let replies = b3_mock_replies();
    let server = MockHlServer::start_rejecting_duplicate_nonces(replies)?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, dl, ledger) = (test_clock()?, test_deadline()?, HlTestLedger::new());
    let catalog = fetch_hl_catalog(&rt, &server.origin, HlEnv::Testnet, &clock)?;
    let (scope, policy, builder) = (
        hl_scope(Mode::Demo),
        hl_policy(Mode::Demo, "50000")?,
        test_builder(HlEnv::Testnet, 10)?,
    );
    // Use dedicated wallet address with default shared registry (NO manual tracker injection!).
    let acct = HlAccountBinding::new("acct-hl-01", HlEnv::Testnet, WALLET, HL_SDK_TEST_ADDR, None)?;
    let mut b_ev = builder;
    b_ev.approval_evidence = Some(HlBuilderApprovalEvidence::new(
        HlEnv::Testnet,
        &acct.master_address,
        TEST_BUILDER_ADDR,
        10,
        now_instant()?,
    )?);
    let c1 = b3_client(&acct, &b_ev, &server.origin)?;
    let c2 = b3_client(&acct, &b_ev, &server.origin)?;

    let ord = btc_1k_order(
        HlEnv::Testnet,
        "acct-hl-01",
        NOW_SECS,
        "0.02",
        "50000",
        false,
        "0",
    )?;
    let i1 = hl_intent("BTC", OrderSide::Buy, 1);
    let i2 = hl_intent("BTC", OrderSide::Buy, 2);
    let fp1 = hl_order_fingerprint(HlEnv::Testnet, &scope, &acct, &i1, &ord, Some(&b_ev))?;
    let fp2 = hl_order_fingerprint(HlEnv::Testnet, &scope, &acct, &i2, &ord, Some(&b_ev))?;
    let (a1, a2) = (hl_approval(&i1, &fp1)?, hl_approval(&i2, &fp2)?);
    let g1 = HlWriteGuard {
        policy: &policy,
        approval: &a1,
        intent_key: &i1,
        scope: &scope,
        account: &acct,
        catalog: &catalog,
    };
    let g2 = HlWriteGuard {
        policy: &policy,
        approval: &a2,
        intent_key: &i2,
        scope: &scope,
        account: &acct,
        catalog: &catalog,
    };

    // Sequential: Intent 1 succeeds (1,000 USDC = 1x); Intent 2 on same snapshot via separate client c2 fails!
    let r1 = rt.block_on(c1.submit_order(&g1, &ord, &ledger, &clock, dl))?;
    assert!(matches!(r1, HlOrderSubmitOutcome::Dispatched { .. }));
    let r2 = rt.block_on(c2.submit_order(&g2, &ord, &ledger, &clock, dl));
    assert_eq!(
        r2.err().map(|e| e.kind),
        Some(HlErrorKind::LeverageLimitExceeded)
    );

    assert_b3_concurrent_double_spend(
        &server.origin,
        &ledger,
        &clock,
        dl,
        (&acct, &b_ev, &scope, &policy, &catalog, &ord),
    )?;
    // Only 1 catalog /info + 2 /exchange requests total!
    assert_eq!(server.finish()?.len(), 3);
    Ok(())
}

type B3Ctx<'a> = (
    &'a HlAccountBinding,
    &'a quantus_connector::HlBuilderConfig,
    &'a quantus_connector::Scope,
    &'a quantus_connector::PolicySnapshot,
    &'a quantus_connector::HlPerpCatalog,
    &'a HlNewOrderRequest,
);

fn assert_b3_concurrent_double_spend(
    origin: &str,
    ledger: &HlTestLedger,
    clock: &qb_types::time::FixedClock,
    dl: qb_types::time::Deadline,
    (acct, b_ev, scope, policy, catalog, ord): B3Ctx<'_>,
) -> TestResult {
    // Concurrent: two intents on an isolated fresh tracker -> exactly one succeeds, one LeverageLimitExceeded!
    let tracker = Arc::new(HlExposureTracker::new());
    let cc = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_feature_gate(write_gate())
            .with_builder(b_ev.clone())
            .with_exposure_tracker(tracker)
            .with_base_url_override(origin),
        test_signer(false)?,
    )?;
    let (i3, i4) = (
        hl_intent("BTC", OrderSide::Buy, 3),
        hl_intent("BTC", OrderSide::Buy, 4),
    );
    let fp3 = hl_order_fingerprint(HlEnv::Testnet, scope, acct, &i3, ord, Some(b_ev))?;
    let fp4 = hl_order_fingerprint(HlEnv::Testnet, scope, acct, &i4, ord, Some(b_ev))?;
    let (a3, a4) = (hl_approval(&i3, &fp3)?, hl_approval(&i4, &fp4)?);
    let g3 = HlWriteGuard {
        policy,
        approval: &a3,
        intent_key: &i3,
        scope,
        account: acct,
        catalog,
    };
    let g4 = HlWriteGuard {
        policy,
        approval: &a4,
        intent_key: &i4,
        scope,
        account: acct,
        catalog,
    };
    let barrier = std::sync::Barrier::new(2);
    let (res3, res4) = std::thread::scope(|s| -> TestResult<_> {
        let h1 = s.spawn(|| -> Result<_, String> {
            let r = Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            barrier.wait();
            Ok(r.block_on(cc.submit_order(&g3, ord, ledger, clock, dl)))
        });
        let h2 = s.spawn(|| -> Result<_, String> {
            let r = Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            barrier.wait();
            Ok(r.block_on(cc.submit_order(&g4, ord, ledger, clock, dl)))
        });
        let r3 = h1.join().map_err(|_| "thread 1 panicked")??;
        let r4 = h2.join().map_err(|_| "thread 2 panicked")??;
        Ok((r3, r4))
    })?;
    assert!(res3.is_ok() ^ res4.is_ok());
    let err_kind = res3.err().or_else(|| res4.err()).map(|e| e.kind);
    assert_eq!(err_kind, Some(HlErrorKind::LeverageLimitExceeded));
    Ok(())
}

#[test]
fn n4_seven_decimal_perp_size_rejected_by_wire_and_signer() -> TestResult {
    // N4: 7-decimal perp size rejected by both HlOrderWire and HlSignerPort!
    let wire_err = HlOrderWire::build(
        0,
        true,
        dec("50000")?,
        dec("0.0000001")?,
        false,
        HlOrderTypeSpec::Limit {
            tif: HlTimeInForce::Gtc,
        },
        None,
    );
    assert_eq!(
        wire_err.err().map(|e| e.kind),
        Some(HlErrorKind::PrecisionViolation)
    );
    let forged = HlOrderWire {
        asset: 0,
        is_buy: true,
        limit_px_wire: "50000".to_owned(),
        sz_wire: "0.0000001".to_owned(),
        reduce_only: false,
        order_type: HlOrderTypeSpec::Limit {
            tif: HlTimeInForce::Gtc,
        },
        cloid: None,
    };
    let signer = test_signer(false)?;
    assert_eq!(
        signer
            .sign_l1_action(
                "agent-key-1",
                HlEnv::Testnet,
                &HlTypedL1Action::Order {
                    orders: vec![forged],
                    grouping: HlGrouping::Na,
                    builder: None
                },
                None,
                1_763_769_600_000,
                None,
            )
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::PrecisionViolation)
    );
    Ok(())
}

fn b3_mock_replies() -> Vec<MockHlReply> {
    vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::ok(json!({
            "status": "ok",
            "response": { "type": "order", "data": { "statuses": [{
                "filled": { "totalSz": "0.02", "avgPx": "50000", "oid": 901 }
            }] } }
        })),
        MockHlReply::ok(json!({
            "status": "ok",
            "response": { "type": "order", "data": { "statuses": [{
                "filled": { "totalSz": "0.02", "avgPx": "50000", "oid": 902 }
            }] } }
        })),
    ]
}

fn b3_client(
    acct: &HlAccountBinding,
    b_ev: &quantus_connector::HlBuilderConfig,
    origin: &str,
) -> TestResult<
    HlOrderClient<quantus_connector::HlK256Signer<quantus_connector::InMemoryHlSignerKeyStore>>,
> {
    Ok(HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_feature_gate(write_gate())
            .with_builder(b_ev.clone())
            .with_base_url_override(origin),
        test_signer(false)?,
    )?)
}
