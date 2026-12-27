use std::io::Cursor;

use quantus_connector::{Broker, BrokerConfig, McpServer, StaticMcpPolicy, MCP_PROTOCOL_VERSION};
use serde_json::{json, Value};

use crate::server::{
    all_venues_policy, binance_cfg, dbfi_cfg, deadline, fixed_clock, ptr, runtime, send_rpc,
    toss_cfg, MockLoopbackServer, TestResult,
};

#[test]
fn stdio_handshake_ping_and_tools_list_register_only_11_read_tools() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let broker = Broker::read_only(BrokerConfig::new())?;
    let server = McpServer::new(broker, StaticMcpPolicy::new(all_venues_policy()?));

    let script = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-03-26\"}}\n",
        "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\"}\n"
    );
    let mut output = Vec::new();
    rt.block_on(server.serve_jsonrpc(
        Cursor::new(script.as_bytes()),
        &mut output,
        &clock,
        deadline()?,
    ))?;

    let text = String::from_utf8(output)?;
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines.len(),
        3,
        "notifications/initialized must emit no line"
    );

    let init: Value = serde_json::from_str(lines.first().ok_or("missing init line")?)?;
    assert_eq!(ptr(&init, "/jsonrpc")?, "2.0");
    assert_eq!(ptr(&init, "/result/protocolVersion")?, MCP_PROTOCOL_VERSION);
    assert_eq!(ptr(&init, "/result/serverInfo/readOnly")?, true);
    assert_eq!(ptr(&init, "/result/serverInfo/writeToolsRegistered")?, 0);
    assert!(ptr(&init, "/result/capabilities/tools")?.is_object());
    assert!(ptr(&init, "/result/capabilities/prompts")?.is_object());

    let ping: Value = serde_json::from_str(lines.get(1).ok_or("missing ping line")?)?;
    assert_eq!(ptr(&ping, "/result")?, &json!({}));

    let tools_resp: Value = serde_json::from_str(lines.get(2).ok_or("missing tools line")?)?;
    assert_eleven_read_only_tools(ptr(&tools_resp, "/result/tools")?)
}

fn assert_eleven_read_only_tools(tools_val: &Value) -> TestResult {
    let tools = tools_val.as_array().ok_or("tools must be array")?;
    assert_eq!(tools.len(), 11);
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    let expected = [
        "get_capabilities",
        "get_quote",
        "get_order_book",
        "get_balance",
        "get_positions",
        "list_orders",
        "get_executions",
        "get_rules",
        "get_portfolio_summary",
        "compare_prices",
        "aggregate_balance",
    ];
    assert_eq!(names, expected);
    for forbidden in [
        "place_order",
        "cancel_order",
        "modify_order",
        "create_order",
    ] {
        assert!(!names.contains(&forbidden));
    }
    for tool in tools {
        assert_eq!(ptr(tool, "/inputSchema/type")?, "object");
        assert_eq!(ptr(tool, "/inputSchema/additionalProperties")?, false);
        assert_eq!(ptr(tool, "/annotations/readOnlyHint")?, true);
        assert_eq!(ptr(tool, "/annotations/destructiveHint")?, false);
    }
    Ok(())
}

#[test]
fn get_capabilities_reports_all_8_venues_and_refusal_reasons() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let dbfi_srv = MockLoopbackServer::start(Vec::new())?;
    let binance_srv = MockLoopbackServer::start(Vec::new())?;
    let toss_srv = MockLoopbackServer::start(Vec::new())?;

    let broker = Broker::read_only(
        BrokerConfig::new()
            .with_dbfi(dbfi_cfg(&dbfi_srv.origin))
            .with_binance(binance_cfg(&binance_srv.origin))
            .with_toss(toss_cfg(&toss_srv.origin, false)),
    )?;
    let direct = broker.capabilities();
    assert!(direct.read_only);
    assert_eq!(direct.write_tools_registered, 0);
    assert_eq!(direct.venues.len(), 8);

    let server = McpServer::new(broker, StaticMcpPolicy::new(all_venues_policy()?));
    let resp = send_rpc(
        &rt,
        &server,
        &clock,
        &json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "get_capabilities", "arguments": {} }
        }),
    )?;
    assert_eq!(ptr(&resp, "/result/isError")?, false);
    let body = ptr(&resp, "/result/structuredContent")?;
    let venues = ptr(body, "/venues")?
        .as_array()
        .ok_or("venues array missing")?;
    assert_eq!(venues.len(), 8);
    assert_eq!(ptr(find_venue(venues, "dbfi")?, "/configured")?, true);
    assert_eq!(ptr(find_venue(venues, "binance")?, "/configured")?, true);
    assert_eq!(ptr(find_venue(venues, "toss")?, "/configured")?, true);
    assert_eq!(ptr(find_venue(venues, "bybit")?, "/configured")?, false);
    assert_eq!(
        ptr(find_venue(venues, "bybit")?, "/not_configured_reason")?,
        "not_configured"
    );
    assert_eq!(ptr(find_venue(venues, "okx")?, "/configured")?, false);
    assert_eq!(ptr(find_venue(venues, "kis")?, "/configured")?, false);
    assert_eq!(ptr(find_venue(venues, "grvt")?, "/configured")?, false);
    assert_eq!(ptr(find_venue(venues, "kiwoom")?, "/configured")?, false);

    let toss_json = find_venue(venues, "toss")?.to_string();
    assert!(toss_json.contains("pilot_disabled"));
    assert!(toss_json.contains("equity_broker_funding_rate_not_supported"));
    assert!(find_venue(venues, "bybit")?
        .to_string()
        .contains("bybit_funding_rate_not_supported"));

    let fields = body.as_object().ok_or("capabilities object missing")?;
    let expected = [
        "status",
        "read_only",
        "write_tools_registered",
        "mode",
        "policy_generation",
        "observed_at",
        "venues",
    ];
    assert_eq!(fields.len(), expected.len());
    for key in expected {
        assert!(fields.contains_key(key), "missing capability field {key}");
    }

    assert!(dbfi_srv.finish()?.is_empty());
    assert!(binance_srv.finish()?.is_empty());
    assert!(toss_srv.finish()?.is_empty());
    Ok(())
}

#[test]
fn get_capabilities_filters_venue_and_rejects_invalid_venue() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let broker = Broker::read_only(BrokerConfig::new())?;
    let server = McpServer::new(broker, StaticMcpPolicy::new(all_venues_policy()?));

    let filtered = send_rpc(
        &rt,
        &server,
        &clock,
        &json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": { "name": "get_capabilities", "arguments": { "venue": "toss" } }
        }),
    )?;
    assert_eq!(
        ptr(&filtered, "/result/structuredContent/venues")?
            .as_array()
            .map(Vec::len),
        Some(1)
    );

    let invalid = send_rpc(
        &rt,
        &server,
        &clock,
        &json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": { "name": "get_capabilities", "arguments": { "venue": "upbit" } }
        }),
    )?;
    assert_eq!(ptr(&invalid, "/error/code")?, -32_602);
    assert_eq!(ptr(&invalid, "/error/data/reason")?, "mcp_invalid_venue");
    Ok(())
}

fn find_venue<'a>(venues: &'a [Value], name: &str) -> Result<&'a Value, &'static str> {
    venues
        .iter()
        .find(|v| v.get("venue").and_then(Value::as_str) == Some(name))
        .ok_or("venue missing")
}

#[test]
fn prompts_list_and_prompts_get_return_three_read_only_workflows() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let broker = Broker::read_only(BrokerConfig::new())?;
    let server = McpServer::new(broker, StaticMcpPolicy::new(all_venues_policy()?));

    let list_resp = send_rpc(
        &rt,
        &server,
        &clock,
        &json!({ "jsonrpc": "2.0", "id": 20, "method": "prompts/list" }),
    )?;
    let prompts = ptr(&list_resp, "/result/prompts")?
        .as_array()
        .ok_or("prompts array missing")?;
    let names: Vec<&str> = prompts
        .iter()
        .filter_map(|p| p.get("name").and_then(Value::as_str))
        .collect();
    assert_eq!(
        names,
        ["market_analysis", "portfolio_review", "arbitrage_scan"]
    );

    for (idx, name) in names.iter().enumerate() {
        let get_resp = send_rpc(
            &rt,
            &server,
            &clock,
            &json!({
                "jsonrpc": "2.0",
                "id": 30 + idx,
                "method": "prompts/get",
                "params": {
                    "name": name,
                    "arguments": { "symbol": "005930", "venue": "dbfi" }
                }
            }),
        )?;
        let msg = ptr(&get_resp, "/result/messages/0/content/text")?
            .as_str()
            .ok_or("prompt text missing")?;
        assert!(msg.contains("READ-ONLY"));
        assert!(msg.contains("write_tools_registered=0"));
        assert!(msg.contains("get_capabilities"));
    }

    let bad_prompt = send_rpc(
        &rt,
        &server,
        &clock,
        &json!({
            "jsonrpc": "2.0",
            "id": 40,
            "method": "prompts/get",
            "params": { "name": "execute_trade" }
        }),
    )?;
    assert_eq!(ptr(&bad_prompt, "/error/code")?, -32_602);
    assert_eq!(
        ptr(&bad_prompt, "/error/data/reason")?,
        "mcp_unknown_prompt"
    );
    Ok(())
}
