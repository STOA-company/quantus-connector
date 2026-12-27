//! Integration tests for `HlTerminalMcpServer` read & preview tools.
use quantus_connector::{HlEnv, HlTerminalMcpConfig, HlTerminalMcpServer, HL_TERMINAL_TOOLS};
use serde_json::{json, Value};
use tokio::runtime::Builder;

use crate::{
    mock_server::{MockHlReply, MockHlServer},
    support::{
        sample_meta_and_ctxs_fixture, test_clock, test_deadline, TestResult, TEST_BUILDER_ADDR,
    },
};

pub(crate) fn slot_addr(byte: u8) -> String {
    format!("0x{:040x}", u128::from(byte) + 0x200)
}

pub(crate) fn call_line(
    server: &HlTerminalMcpServer,
    id: u64,
    method: &str,
    params: Value,
) -> TestResult<Value> {
    let rt = Builder::new_current_thread().enable_all().build()?;
    let (clock, dl) = (test_clock()?, test_deadline()?);
    let req = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string();
    let reply = rt
        .block_on(server.handle_jsonrpc_line(&req, &clock, dl))
        .ok_or("expected jsonrpc reply")?;
    Ok(serde_json::from_str(&reply)?)
}

#[test]
fn terminal_mcp_lists_exact_three_tools_with_safety_annotations() -> TestResult {
    let server = HlTerminalMcpServer::new(
        HlTerminalMcpConfig::new(HlEnv::Testnet).with_base_url_override("http://127.0.0.1:9"),
    )?;
    let init = call_line(
        &server,
        1,
        "initialize",
        json!({ "protocolVersion": "2025-03-26" }),
    )?;
    assert_eq!(
        init.pointer("/result/serverInfo/terminalToolsRegistered")
            .and_then(Value::as_u64),
        Some(3)
    );
    assert_eq!(
        call_line(&server, 2, "ping", json!({}))?.get("result"),
        Some(&json!({}))
    );

    let list = call_line(&server, 3, "tools/list", json!({}))?;
    let tools = list
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .ok_or("tools array")?;
    assert_eq!(tools.len(), 3);
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    assert_eq!(names, HL_TERMINAL_TOOLS);
    for idx in [0_usize, 1_usize] {
        assert_eq!(
            tools
                .get(idx)
                .and_then(|t| t.pointer("/annotations/readOnlyHint"))
                .and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            tools
                .get(idx)
                .and_then(|t| t.pointer("/annotations/destructiveHint"))
                .and_then(Value::as_bool),
            Some(false)
        );
    }
    assert_eq!(
        tools
            .get(2)
            .and_then(|t| t.pointer("/annotations/destructiveHint"))
            .and_then(Value::as_bool),
        Some(true)
    );
    Ok(())
}

#[test]
fn hl_funding_oi_read_returns_exact_decimals_from_mock_info() -> TestResult {
    let mock = MockHlServer::start(vec![
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
        MockHlReply::ok(sample_meta_and_ctxs_fixture()),
    ])?;
    let server = HlTerminalMcpServer::new(
        HlTerminalMcpConfig::new(HlEnv::Testnet).with_base_url_override(&mock.origin),
    )?;
    let single = call_line(
        &server,
        10,
        "tools/call",
        json!({ "name": "hl_funding_oi_read", "arguments": { "coin": "BTC" } }),
    )?;
    assert_eq!(
        single.pointer("/result/isError").and_then(Value::as_bool),
        Some(false)
    );
    let btc = single
        .pointer("/result/structuredContent/markets/0")
        .ok_or("btc entry")?;
    assert_eq!(btc.get("coin").and_then(Value::as_str), Some("BTC"));
    assert_eq!(
        btc.get("funding").and_then(Value::as_str),
        Some("0.0000125")
    );
    assert_eq!(
        btc.get("open_interest").and_then(Value::as_str),
        Some("2500.5")
    );
    assert_eq!(btc.get("mark_px").and_then(Value::as_str), Some("47625.5"));
    assert_eq!(
        single
            .pointer("/result/structuredContent/env")
            .and_then(Value::as_str),
        Some("testnet")
    );

    let default_symbols = call_line(
        &server,
        11,
        "tools/call",
        json!({ "name": "hl_funding_oi_read", "arguments": {} }),
    )?;
    let rows = default_symbols
        .pointer("/result/structuredContent/markets")
        .and_then(Value::as_array)
        .ok_or("markets array")?;
    assert_eq!(rows.len(), 6);
    assert_eq!(mock.finish()?.len(), 2);
    Ok(())
}

#[test]
fn hl_approve_builder_fee_preview_is_offline_and_fail_closed() -> TestResult {
    let mock = MockHlServer::start(vec![])?;
    let server = HlTerminalMcpServer::new(
        HlTerminalMcpConfig::new(HlEnv::Testnet).with_base_url_override(&mock.origin),
    )?;
    let off = call_line(
        &server,
        20,
        "tools/call",
        json!({ "name": "hl_approve_builder_fee_preview", "arguments": {} }),
    )?;
    assert_eq!(
        off.pointer("/result/structuredContent/opt_in_enabled")
            .and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        off.pointer("/result/structuredContent/http_calls")
            .and_then(Value::as_u64),
        Some(0)
    );

    let ok = call_line(
        &server,
        21,
        "tools/call",
        json!({
            "name": "hl_approve_builder_fee_preview",
            "arguments": {
                "env": "testnet", "market_kind": "perp",
                "builder_address": TEST_BUILDER_ADDR, "nonce": 12345,
                "fee_tenths_bp": 20,
                "sub_builders": [
                    { "address": slot_addr(1), "share": 50_000, "label": "aff-1" },
                    { "address": slot_addr(2), "share": 25_000, "label": "aff-2" }
                ]
            }
        }),
    )?;
    let sc = ok
        .pointer("/result/structuredContent")
        .ok_or("structuredContent")?;
    assert_eq!(sc.get("fee_tenths_bp").and_then(Value::as_u64), Some(20));
    assert_eq!(sc.get("maxFeeRate").and_then(Value::as_str), Some("0.02%"));
    assert_eq!(sc.get("cap_tenths_bp").and_then(Value::as_u64), Some(100));
    assert_eq!(
        sc.get("sub_builder_total_share").and_then(Value::as_u64),
        Some(75_000)
    );
    assert_eq!(
        sc.get("primary_builder_share").and_then(Value::as_u64),
        Some(25_000)
    );
    assert_eq!(sc.get("http_calls").and_then(Value::as_u64), Some(0));
    assert!(sc
        .get("digest_hex")
        .and_then(Value::as_str)
        .is_some_and(|s| s.starts_with("0x") && s.len() == 66));
    let no_fee = call_line(
        &server,
        22,
        "tools/call",
        json!({
            "name": "hl_approve_builder_fee_preview",
            "arguments": { "builder_address": TEST_BUILDER_ADDR, "nonce": 12345 }
        }),
    )?;
    assert!(no_fee.pointer("/result/structuredContent").is_none());
    assert!(mock.finish()?.is_empty());
    Ok(())
}

#[test]
fn hl_approve_builder_fee_preview_rejects_cap_and_six_slots() -> TestResult {
    let server = HlTerminalMcpServer::new(
        HlTerminalMcpConfig::new(HlEnv::Testnet).with_base_url_override("http://127.0.0.1:9"),
    )?;
    let cap_err = call_line(
        &server,
        22,
        "tools/call",
        json!({
            "name": "hl_approve_builder_fee_preview",
            "arguments": {
                "market_kind": "perp", "builder_address": TEST_BUILDER_ADDR,
                "fee_tenths_bp": 101, "nonce": 12345
            }
        }),
    )?;
    assert!(cap_err.get("error").is_some());

    let six_subs: Vec<Value> = (1_u8..=6)
        .map(|i| json!({ "address": slot_addr(i), "share": 2 }))
        .collect();
    let slot_err = call_line(
        &server,
        23,
        "tools/call",
        json!({
            "name": "hl_approve_builder_fee_preview",
            "arguments": {
                "market_kind": "perp", "builder_address": TEST_BUILDER_ADDR,
                "fee_tenths_bp": 20, "nonce": 12345, "sub_builders": six_subs
            }
        }),
    )?;
    assert!(slot_err
        .to_string()
        .contains("hl_sub_builder_too_many_slots"));
    Ok(())
}
