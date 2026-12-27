//! `builder.s` fee sharing: wire shape, pinned MessagePack bytes, invariants, MCP input, and the
//! signed `/exchange` body sent to a loopback mock.
use std::sync::Arc;

use quantus_connector::{
    hl_action_hash, hl_build_order_action, hl_msgpack_encode, hl_order_fingerprint,
    hl_phantom_agent_digest, hl_recover_signer_from_digest, hl_reference_specs,
    HlBuilderApprovalEvidence, HlBuilderConfig, HlBuilderMarketKind, HlEnv, HlError,
    HlExposureTracker, HlFeatureGate, HlGrouping, HlNewOrderRequest, HlOrderClient,
    HlOrderClientConfig, HlOrderSubmitOutcome, HlOrderTypeSpec, HlOrderWire, HlSignature,
    HlSubBuilderRouteConfig, HlSubBuilderSlot, HlTerminalMcpConfig, HlTerminalMcpServer,
    HlTimeInForce, HlWriteGuard, Mode, OrderSide, HL_MAX_SUB_BUILDER_SLOTS,
    HL_SUB_BUILDER_SHARE_SCALE, HL_ZERO_ADDRESS,
};
use serde_json::{json, Value};
use tokio::runtime::Builder;

use crate::{
    hl_terminal_mcp_tests::{call_line, slot_addr},
    mock_server::{HlTestLedger, MockHlReply, MockHlServer},
    support::{
        dec, fetch_hl_catalog, hl_account, hl_approval, hl_exposure, hl_intent, hl_isolated,
        hl_market_ref, hl_policy, hl_scope, now_instant, sample_meta_and_ctxs_fixture,
        test_builder, test_clock, test_deadline, test_signer, TestResult, HL_SDK_TEST_ADDR,
        TEST_BUILDER_ADDR, TEST_USER_ADDR,
    },
};

/// Produced independently with Python `msgpack.packb` for the same orders.
const MSGPACK_NO_SUBS: &str = "84a474797065a56f72646572a66f72646572739186a16100a162c3a170a53530303030a173a4302e3031a172c2a17481a56c696d697481a3746966a3477463a867726f7570696e67a26e61a76275696c64657282a162d92a307832323232323232323232323232323232323232323232323232323232323232323232323232323232a16614";
const MSGPACK_TWO_SUBS: &str = "84a474797065a56f72646572a66f72646572739186a16100a162c3a170a53530303030a173a4302e3031a172c2a17481a56c696d697481a3746966a3477463a867726f7570696e67a26e61a76275696c64657283a162d92a307832323232323232323232323232323232323232323232323232323232323232323232323232323232a16614a1739282a162d92a307830303030303030303030303030303030303030303030303030303030303030303030303030323031a173cdc35082a162d92a307830303030303030303030303030303030303030303030303030303030303030303030303030323032a173cd3039";

fn slots(shares: &[u32]) -> TestResult<Vec<HlSubBuilderSlot>> {
    let mut out = Vec::new();
    for (byte, share) in (1_u8..).zip(shares) {
        out.push(HlSubBuilderSlot::new(&slot_addr(byte), *share, None)?);
    }
    Ok(out)
}

fn route(
    kind: HlBuilderMarketKind,
    fee: u32,
    max: u32,
    subs: Vec<HlSubBuilderSlot>,
) -> Result<HlSubBuilderRouteConfig, HlError> {
    HlSubBuilderRouteConfig::new(kind, TEST_BUILDER_ADDR, fee, max, subs)
}

fn reason<T>(result: Result<T, HlError>) -> String {
    result.err().map_or_else(String::new, |e| e.reason)
}

fn evidence(env: HlEnv, builder: &str, max: u32) -> TestResult<HlBuilderApprovalEvidence> {
    Ok(HlBuilderApprovalEvidence::new(
        env,
        TEST_USER_ADDR,
        builder,
        max,
        now_instant()?,
    )?)
}

fn doc_order() -> TestResult<HlOrderWire> {
    Ok(HlOrderWire::build(
        0,
        true,
        dec("50000")?,
        dec("0.01")?,
        false,
        HlOrderTypeSpec::Limit {
            tif: HlTimeInForce::Gtc,
        },
        None,
    )?)
}

#[test]
fn two_sub_builders_match_the_documented_shape_and_pinned_msgpack() -> TestResult {
    let hook = route(HlBuilderMarketKind::Perp, 20, 30, slots(&[50_000, 12_345])?)?
        .build_order_hook(
            HlEnv::Testnet,
            Some(evidence(HlEnv::Testnet, TEST_BUILDER_ADDR, 25)?),
        )?;
    assert_eq!(hook.fee_tenths_bp, 20);
    assert_eq!(hook.max_fee_tenths_bp, 25);
    assert_eq!(hook.remaining_headroom_tenths_bp, 5);
    let derived: Vec<_> = hook
        .allocations
        .iter()
        .map(|a| a.derived_fee_tenths_bp)
        .collect();
    assert_eq!(derived, [dec("10")?, dec("2.469")?]);

    let (mp, js) = hook.build_order_action(&[doc_order()?], HlGrouping::Na)?;
    assert_eq!(
        js.get("builder"),
        Some(&json!({
            "b": TEST_BUILDER_ADDR,
            "f": 20,
            "s": [
                { "b": slot_addr(1), "s": 50_000 },
                { "b": slot_addr(2), "s": 12_345 }
            ]
        }))
    );
    assert_eq!(hex::encode(hl_msgpack_encode(&mp)?), MSGPACK_TWO_SUBS);
    Ok(())
}

#[test]
fn no_sub_builders_omits_s_and_keeps_the_old_bytes() -> TestResult {
    let hook = route(HlBuilderMarketKind::Perp, 20, 20, Vec::new())?
        .build_order_hook(HlEnv::Testnet, None)?;
    let (mp, js) = hook.build_order_action(&[doc_order()?], HlGrouping::Na)?;
    assert_eq!(
        js.get("builder"),
        Some(&json!({ "b": TEST_BUILDER_ADDR, "f": 20 }))
    );
    assert_eq!(hex::encode(hl_msgpack_encode(&mp)?), MSGPACK_NO_SUBS);

    let plain = HlBuilderConfig::new(TEST_BUILDER_ADDR, 20)?;
    let (plain_mp, plain_js) =
        hl_build_order_action(&[doc_order()?], HlGrouping::Na, Some(&plain))?;
    assert_eq!((plain_mp, plain_js), (mp, js));
    Ok(())
}

#[test]
fn fee_invariants_reject() -> TestResult {
    let perp = HlBuilderMarketKind::Perp;
    let spot = HlBuilderMarketKind::Spot;
    for (kind, fee, max, want) in [
        (perp, 0, 20, "hl_builder_fee_must_be_positive"),
        (perp, 101, 101, "hl_builder_fee_exceeds_perp_cap"),
        (perp, 20, 101, "hl_builder_fee_exceeds_perp_cap"),
        (spot, 1_001, 1_001, "hl_builder_fee_exceeds_spot_cap"),
        (perp, 21, 20, "hl_builder_fee_exceeds_configured_max"),
    ] {
        assert_eq!(reason(route(kind, fee, max, slots(&[1])?)), want);
    }
    assert!(route(perp, 100, 100, slots(&[1])?).is_ok());
    let spot_route = route(spot, 1_000, 1_000, slots(&[1])?)?;
    assert_eq!(
        reason(spot_route.build_order_hook(HlEnv::Testnet, None)),
        "hl_sub_builder_perp_only_order_hook"
    );

    let ok = route(perp, 20, 20, slots(&[1])?)?;
    for (ev, want) in [
        (
            evidence(HlEnv::Testnet, TEST_BUILDER_ADDR, 19)?,
            "hl_builder_fee_exceeds_user_approval",
        ),
        (
            evidence(HlEnv::Mainnet, TEST_BUILDER_ADDR, 20)?,
            "hl_builder_approval_env_mismatch",
        ),
        (
            evidence(HlEnv::Testnet, &slot_addr(9), 20)?,
            "hl_builder_approval_builder_mismatch",
        ),
    ] {
        assert_eq!(reason(ok.build_order_hook(HlEnv::Testnet, Some(ev))), want);
    }
    // A zero fee cannot be shared, even when the config is built without a route.
    assert_eq!(
        reason(HlBuilderConfig::new(TEST_BUILDER_ADDR, 0)?.with_sub_builders(slots(&[1])?)),
        "hl_builder_fee_must_be_positive"
    );
    Ok(())
}

#[test]
fn sub_builder_invariants_reject() -> TestResult {
    let build = |subs| reason(route(HlBuilderMarketKind::Perp, 20, 20, subs));
    assert_eq!(HL_MAX_SUB_BUILDER_SLOTS, 5);
    assert_eq!(build(slots(&[20_000; 5])?), "");
    assert_eq!(build(slots(&[1; 6])?), "hl_sub_builder_too_many_slots");
    assert_eq!(
        build(slots(&[HL_SUB_BUILDER_SHARE_SCALE, 1])?),
        "hl_sub_builder_share_sum_exceeds_total"
    );

    let mixed_case = "0x00000000000000000000000000000000000000AB";
    let lower = mixed_case.to_lowercase();
    assert_eq!(
        build(vec![
            HlSubBuilderSlot::new(mixed_case, 5, None)?,
            HlSubBuilderSlot::new(&lower, 5, None)?,
        ]),
        "hl_sub_builder_duplicate_address"
    );
    assert_eq!(
        build(vec![HlSubBuilderSlot::new(TEST_BUILDER_ADDR, 5, None)?]),
        "hl_sub_builder_is_primary_builder"
    );
    let not_normalized = HlSubBuilderSlot {
        address: mixed_case.to_owned(),
        share: 5,
        label: None,
    };
    assert_eq!(
        build(vec![not_normalized]),
        "hl_sub_builder_address_not_normalized"
    );

    assert_eq!(
        reason(HlSubBuilderSlot::new(&slot_addr(1), 0, None)),
        "hl_sub_builder_zero_share"
    );
    assert_eq!(
        reason(HlSubBuilderSlot::new(&slot_addr(1), 100_001, None)),
        "hl_sub_builder_share_exceeds_total"
    );
    assert_eq!(
        reason(HlSubBuilderSlot::new(HL_ZERO_ADDRESS, 1, None)),
        "hl_builder_zero_address"
    );
    assert!(HlSubBuilderSlot::new("0x12", 1, None).is_err());
    assert_eq!(
        reason(HlSubBuilderSlot::new(&slot_addr(1), 1, Some("a\nb"))),
        "hl_sub_builder_invalid_label"
    );

    // Public fields edited after validation are caught again when the action is built.
    let mut cfg = HlBuilderConfig::new(TEST_BUILDER_ADDR, 20)?.with_sub_builders(slots(&[1])?)?;
    cfg.sub_builders = slots(&[60_000, 60_000])?;
    assert_eq!(
        reason(hl_build_order_action(
            &[doc_order()?],
            HlGrouping::Na,
            Some(&cfg)
        )),
        "hl_sub_builder_share_sum_exceeds_total"
    );
    Ok(())
}

#[test]
fn mcp_order_preview_takes_shares_and_refuses_the_old_absolute_fee() -> TestResult {
    let server = HlTerminalMcpServer::new(
        HlTerminalMcpConfig::new(HlEnv::Testnet).with_base_url_override("http://127.0.0.1:9"),
    )?;
    let call = |tool: &str, subs: Value| {
        call_line(
            &server,
            1,
            "tools/call",
            json!({ "name": tool, "arguments": {
                "asset": 0, "is_buy": true, "limit_px": "50000", "size": "0.01", "nonce": 7,
                "builder_address": TEST_BUILDER_ADDR, "fee_tenths_bp": 20, "sub_builders": subs
            } }),
        )
    };
    let ok = call(
        "hl_testnet_order_submit",
        json!([{ "address": slot_addr(1), "share": 12_345, "label": "aff-1" }]),
    )?;
    assert_eq!(
        ok.pointer("/result/structuredContent/action/builder"),
        Some(&json!({
            "b": TEST_BUILDER_ADDR, "f": 20, "s": [{ "b": slot_addr(1), "s": 12_345 }]
        }))
    );
    assert_eq!(
        ok.pointer("/result/structuredContent/sub_builder_allocations"),
        Some(&json!([{
            "slot_index": 0, "address": slot_addr(1), "label": "aff-1",
            "share": 12_345, "derived_fee_tenths_bp": "2.469"
        }]))
    );
    for tool in ["hl_testnet_order_submit", "hl_approve_builder_fee_preview"] {
        for (sub, want) in [
            (
                json!({ "address": slot_addr(1), "fee_tenths_bp": 5 }),
                "hl_sub_builder_absolute_fee_unsupported_use_share",
            ),
            (
                json!({ "address": slot_addr(1), "share": 5, "fee_tenths_bp": 5 }),
                "hl_sub_builder_absolute_fee_unsupported_use_share",
            ),
            (
                json!({ "address": slot_addr(1) }),
                "hl_sub_builder_missing_share",
            ),
            (
                json!({ "address": slot_addr(1), "share": 5, "bps": 5 }),
                "hl_sub_builder_unknown_field",
            ),
        ] {
            let reply = call(tool, json!([sub]))?;
            assert!(reply.get("error").is_some(), "{reply}");
            assert!(reply.to_string().contains(want), "{reply}");
        }
    }
    Ok(())
}

fn btc_buy() -> TestResult<HlNewOrderRequest> {
    Ok(HlNewOrderRequest {
        spec: hl_reference_specs().first().ok_or("no BTC")?.clone(),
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

/// Rebuilds the action with `builder` and recovers who signed the captured `/exchange` body.
fn recover_sent_signer(body: &Value, builder: &HlBuilderConfig) -> TestResult<String> {
    let cloid = body.pointer("/action/orders/0/c").and_then(Value::as_str);
    let tif = HlOrderTypeSpec::Limit {
        tif: HlTimeInForce::Gtc,
    };
    let wire = HlOrderWire::build(0, true, dec("47625")?, dec("0.01")?, false, tif, cloid)?;
    let (mp, _) = hl_build_order_action(&[wire], HlGrouping::Na, Some(builder))?;
    let nonce = body.get("nonce").and_then(Value::as_u64).ok_or("nonce")?;
    let expires = body.get("expiresAfter").and_then(Value::as_u64);
    let digest =
        hl_phantom_agent_digest(hl_action_hash(&mp, None, nonce, expires)?, HlEnv::Testnet);
    let sig = body.get("signature").ok_or("signature")?;
    let part = |key: &str| {
        let text = sig.get(key).and_then(Value::as_str).unwrap_or("");
        format!("0x{:0>64}", text.trim_start_matches("0x"))
    };
    let v = sig.get("v").and_then(Value::as_u64).ok_or("v")?;
    let signature = HlSignature {
        r: part("r"),
        s: part("s"),
        v: u8::try_from(v)?,
    };
    Ok(hl_recover_signer_from_digest(digest, &signature)?)
}

#[test]
fn order_client_signs_and_sends_sub_builders_bound_to_the_approval() -> TestResult {
    let server = MockHlServer::start(vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::ok(
            json!({ "status": "ok", "response": { "type": "order", "data": {
            "statuses": [{ "resting": { "oid": 77 } }]
        } } }),
        ),
    ])?;
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, ledger) = (test_clock()?, HlTestLedger::new());
    let (scope, acct) = (hl_scope(Mode::Demo), hl_account(HlEnv::Testnet, None)?);
    let catalog = fetch_hl_catalog(&rt, &server.origin, HlEnv::Testnet, &clock)?;
    let plain = test_builder(HlEnv::Testnet, 10)?;
    let shared = plain.clone().with_sub_builders(slots(&[50_000, 12_345])?)?;
    let other = plain.clone().with_sub_builders(slots(&[50_000, 12_346])?)?;
    let client = HlOrderClient::new(
        HlOrderClientConfig::new(HlEnv::Testnet, acct.clone(), "agent-key-1")
            .with_feature_gate(
                HlFeatureGate::disabled()
                    .with_adapter_enabled(true)
                    .with_allow_real_orders(true),
            )
            .with_builder(shared.clone())
            .with_exposure_tracker(Arc::new(HlExposureTracker::new()))
            .with_base_url_override(&server.origin),
        test_signer(false)?,
    )?;
    let (order, intent) = (btc_buy()?, hl_intent("BTC", OrderSide::Buy, 1));
    let policy = hl_policy(Mode::Demo, "50000")?;
    let submit = |builder: &HlBuilderConfig| -> TestResult<HlOrderSubmitOutcome> {
        let fp = hl_order_fingerprint(
            HlEnv::Testnet,
            &scope,
            &acct,
            &intent,
            &order,
            Some(builder),
        )?;
        let approval = hl_approval(&intent, &fp)?;
        let guard = HlWriteGuard {
            policy: &policy,
            approval: &approval,
            intent_key: &intent,
            scope: &scope,
            account: &acct,
            catalog: &catalog,
        };
        let deadline = test_deadline()?;
        Ok(rt.block_on(client.submit_order(&guard, &order, &ledger, &clock, deadline))?)
    };
    // An approval given for a different split (or none) must not authorize this one.
    assert!(submit(&plain).is_err());
    assert!(submit(&other).is_err());
    assert!(matches!(
        submit(&shared)?,
        HlOrderSubmitOutcome::Dispatched { .. }
    ));

    let seen = server.finish()?;
    assert_eq!(seen.len(), 2);
    let body = &seen.last().ok_or("no exchange request")?.body;
    assert_eq!(
        body.pointer("/action/builder/s"),
        Some(&json!([
            { "b": slot_addr(1), "s": 50_000 }, { "b": slot_addr(2), "s": 12_345 }
        ]))
    );
    assert_eq!(recover_sent_signer(body, &shared)?, HL_SDK_TEST_ADDR);
    Ok(())
}
