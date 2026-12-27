//! Integration tests for `hl_testnet_order_submit` safety guards & mock dispatch.
use quantus_connector::{
    hl_action_hash, hl_build_order_action, hl_phantom_agent_digest, HlBuilderConfig, HlEnv,
    HlGrouping, HlOrderTypeSpec, HlOrderWire, HlSignature, HlSignerPort, HlTerminalMcpConfig,
    HlTerminalMcpServer, HlTerminalOrderGate, HlTimeInForce, HlTypedL1Action,
};
use serde_json::{json, Value};

use crate::{
    hl_terminal_mcp_tests::call_line,
    mock_server::{MockHlReply, MockHlServer},
    support::{dec, test_signer, TestResult, TEST_BUILDER_ADDR},
};

fn sign_test_order(nonce: u64) -> TestResult<HlSignature> {
    let wire = HlOrderWire::build(
        0,
        true,
        dec("47000")?,
        dec("0.01")?,
        false,
        HlOrderTypeSpec::Limit {
            tif: HlTimeInForce::Gtc,
        },
        None,
    )?;
    let builder_cfg = HlBuilderConfig::new(TEST_BUILDER_ADDR, 20)?;
    let typed = HlTypedL1Action::Order {
        orders: vec![wire.clone()],
        grouping: HlGrouping::Na,
        builder: Some(builder_cfg.clone()),
    };
    let (action_mp, _) = hl_build_order_action(&[wire], HlGrouping::Na, Some(&builder_cfg))?;
    let action_hash = hl_action_hash(&action_mp, None, nonce, None)?;
    let _digest = hl_phantom_agent_digest(action_hash, HlEnv::Testnet);
    let signer = test_signer(false)?;
    let signed = signer.sign_l1_action("agent-key-1", HlEnv::Testnet, &typed, None, nonce, None)?;
    Ok(signed.signature)
}

#[test]
fn hl_testnet_order_submit_dry_run_and_mainnet_hard_blocks() -> TestResult {
    assert!(!HlTerminalOrderGate::from_env_lookup(|_| None).allow_real_orders);
    assert!(!HlTerminalOrderGate::from_env_lookup(|_| Some("true".to_owned())).allow_real_orders);
    assert!(HlTerminalOrderGate::from_env_lookup(|_| Some("1".to_owned())).allow_real_orders);

    let mock = MockHlServer::start(vec![])?;
    let server = HlTerminalMcpServer::new(
        HlTerminalMcpConfig::new(HlEnv::Testnet).with_base_url_override(&mock.origin),
    )?;
    let dry = call_line(
        &server,
        30,
        "tools/call",
        json!({
            "name": "hl_testnet_order_submit",
            "arguments": {
                "asset": 0, "is_buy": true, "limit_px": "47000", "size": "0.01",
                "builder_address": TEST_BUILDER_ADDR, "fee_tenths_bp": 20
            }
        }),
    )?;
    assert_eq!(
        dry.pointer("/result/structuredContent/dry_run")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        dry.pointer("/result/structuredContent/http_calls")
            .and_then(Value::as_u64),
        Some(0)
    );
    assert_eq!(
        dry.pointer("/result/structuredContent/action/builder/f")
            .and_then(Value::as_u64),
        Some(20)
    );

    let mainnet_env = call_line(
        &server,
        31,
        "tools/call",
        json!({
            "name": "hl_testnet_order_submit",
            "arguments": { "env": "mainnet", "asset": 0, "is_buy": true, "limit_px": "47000", "size": "0.01" }
        }),
    )?;
    assert!(mainnet_env.get("error").is_some());

    let mainnet_host = call_line(
        &server,
        32,
        "tools/call",
        json!({
            "name": "hl_testnet_order_submit",
            "arguments": {
                "target_host": HlEnv::Mainnet.allowed_host(),
                "asset": 0, "is_buy": true, "limit_px": "47000", "size": "0.01"
            }
        }),
    )?;
    assert!(mainnet_host.get("error").is_some());
    assert!(mock.finish()?.is_empty());
    Ok(())
}

#[test]
fn hl_testnet_order_submit_hits_mock_testnet_and_blocks_external_without_gate() -> TestResult {
    let mock = MockHlServer::start(vec![MockHlReply::ok(json!({
        "status": "ok",
        "response": { "type": "order", "data": { "statuses": [{ "resting": { "oid": 4242 } }] } }
    }))])?;
    let server = HlTerminalMcpServer::new(
        HlTerminalMcpConfig::new(HlEnv::Testnet).with_base_url_override(&mock.origin),
    )?;
    let nonce = 1_763_769_600_123_u64;
    let sig = sign_test_order(nonce)?;
    let live_mock = call_line(
        &server,
        33,
        "tools/call",
        json!({
            "name": "hl_testnet_order_submit",
            "arguments": {
                "env": "testnet", "dry_run": false,
                "asset": 0, "is_buy": true, "limit_px": "47000", "size": "0.01",
                "nonce": nonce, "builder_address": TEST_BUILDER_ADDR, "fee_tenths_bp": 20,
                "signature": { "r": sig.r, "s": sig.s, "v": sig.v }
            }
        }),
    )?;
    assert_eq!(
        live_mock
            .pointer("/result/structuredContent/submitted")
            .and_then(Value::as_bool),
        Some(true)
    );
    let seen = mock.finish()?;
    let req = seen.first().ok_or("expected 1 exchange request")?;
    assert_eq!(seen.len(), 1);
    assert_eq!(req.path, "/exchange");
    assert_eq!(
        req.body
            .pointer("/action/builder/f")
            .and_then(Value::as_u64),
        Some(20)
    );
    assert_eq!(
        req.body
            .pointer("/action/builder/b")
            .and_then(Value::as_str),
        Some(TEST_BUILDER_ADDR)
    );

    let ext_server = HlTerminalMcpServer::new(
        HlTerminalMcpConfig::new(HlEnv::Testnet).with_approved_external_hosts(true),
    )?;
    let ext_blocked = call_line(
        &ext_server,
        34,
        "tools/call",
        json!({
            "name": "hl_testnet_order_submit",
            "arguments": {
                "env": "testnet", "dry_run": false,
                "asset": 0, "is_buy": true, "limit_px": "47000", "size": "0.01",
                "nonce": nonce, "signature": { "r": sig.r, "s": sig.s, "v": sig.v }
            }
        }),
    )?;
    assert_eq!(
        ext_blocked
            .pointer("/error/data/reason")
            .and_then(Value::as_str),
        Some("hl_allow_real_orders_false")
    );
    Ok(())
}
