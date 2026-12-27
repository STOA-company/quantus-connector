use quantus_connector::{McpPolicySnapshot, McpServer, StaticMcpPolicy, Venue};
use serde_json::{json, Value};

use crate::{
    schemas::{NhEnvelope, NhKrBalanceOutput0, NhKrOrderRow, NhKrPositionRow},
    server::{
        deadline, instant_at, json_paged, MockReply, TestResult, FIXED_UNIX_SECS, TEST_ACCOUNT_REF,
    },
};

pub fn tool_call_req(id: u64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    })
}

pub fn nh_policy_with_refs(
    refs: Vec<&str>,
) -> Result<McpPolicySnapshot, Box<dyn std::error::Error>> {
    Ok(McpPolicySnapshot {
        allowed_venues: vec![Venue::Nh],
        allowed_account_refs: refs.into_iter().map(str::to_owned).collect(),
        revoked: false,
        expires_at: Some(instant_at(FIXED_UNIX_SECS + 3_600)?),
        policy_generation: 3,
    })
}

pub fn nh_policy() -> Result<McpPolicySnapshot, Box<dyn std::error::Error>> {
    nh_policy_with_refs(vec![TEST_ACCOUNT_REF])
}

pub fn send_rpc(
    rt: &tokio::runtime::Runtime,
    server: &McpServer<StaticMcpPolicy>,
    clock: &qb_types::time::FixedClock,
    req: &Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    let reply = rt
        .block_on(server.handle_jsonrpc_line(&req.to_string(), clock, deadline()?))
        .ok_or("expected JSON-RPC response line")?;
    Ok(serde_json::from_str(&reply)?)
}

pub fn ptr<'a>(value: &'a Value, path: &str) -> Result<&'a Value, String> {
    value
        .pointer(path)
        .ok_or_else(|| format!("missing pointer {path} in {value}"))
}

pub fn assert_mcp_writes_and_live_blocked(
    rt: &tokio::runtime::Runtime,
    server: &McpServer<StaticMcpPolicy>,
    clock: &qb_types::time::FixedClock,
) -> TestResult {
    let forbidden = send_rpc(
        rt,
        server,
        clock,
        &tool_call_req(
            4,
            "get_quote",
            json!({"venue": "nh", "symbol": "005930", "account_ref": TEST_ACCOUNT_REF, "allow_orders": true}),
        ),
    )?;
    assert!(forbidden.get("error").is_some());
    let write_call = send_rpc(
        rt,
        server,
        clock,
        &tool_call_req(
            5,
            "place_order",
            json!({"venue": "nh", "symbol": "005930", "account_ref": TEST_ACCOUNT_REF}),
        ),
    )?;
    assert!(write_call.get("error").is_some());
    let cancel_call = send_rpc(
        rt,
        server,
        clock,
        &tool_call_req(
            6,
            "cancel_order",
            json!({"venue": "nh", "order_id": "mkt:9001", "account_ref": TEST_ACCOUNT_REF}),
        ),
    )?;
    assert!(cancel_call.get("error").is_some());
    let live_call = send_rpc(
        rt,
        server,
        clock,
        &tool_call_req(
            7,
            "get_quote",
            json!({"venue": "nh", "symbol": "005930", "market": "kr", "product": "stock", "account_ref": TEST_ACCOUNT_REF, "mode": "live"}),
        ),
    )?;
    assert!(live_call.get("error").is_some() || ptr(&live_call, "/result/isError")? == true);
    Ok(())
}

pub fn summary_mixed_orders_replies() -> Result<Vec<MockReply>, serde_json::Error> {
    let open = NhKrOrderRow::kr_limit(
        "0010001",
        "005930",
        "매수",
        ["10", "0", "0", "10"],
        "72000",
        None,
    );
    let filled = NhKrOrderRow::kr_limit(
        "0010002",
        "005930",
        "매수",
        ["5", "5", "0", "0"],
        "72000",
        Some("72000"),
    );
    let cancelled = NhKrOrderRow::kr_limit(
        "0010003",
        "005930",
        "매도",
        ["8", "0", "8", "0"],
        "73000",
        None,
    );
    let partial = NhKrOrderRow::kr_limit(
        "0010004",
        "005930",
        "매수",
        ["10", "3", "0", "7"],
        "72000",
        Some("71900"),
    );
    summary_with_orders_replies(vec![open, filled, cancelled, partial])
}

pub fn summary_with_orders_replies(
    orders: Vec<NhKrOrderRow>,
) -> Result<Vec<MockReply>, serde_json::Error> {
    Ok(vec![
        json_paged(
            &NhEnvelope::with_outputs(
                "00000",
                NhKrBalanceOutput0::summary("5000000", "4200000", None, "5000000"),
                Vec::<NhKrPositionRow>::new(),
            ),
            "N",
            None,
        )?,
        json_paged(
            &NhEnvelope::<NhKrBalanceOutput0, Vec<NhKrPositionRow>>::empty("13578", "no holdings"),
            "N",
            None,
        )?,
        json_paged(&NhEnvelope::ok_out1(orders), "N", None)?,
    ])
}
