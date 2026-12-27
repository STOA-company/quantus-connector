use quantus_connector::{
    Broker, BrokerConfig, McpPolicyError, McpPolicySnapshot, McpServer, StaticMcpPolicy, Venue,
    FORBIDDEN_ARGUMENT_KEYS,
};
use serde_json::{json, Value};

use crate::server::{
    all_venues_policy, dbfi_cfg, deadline, fixed_clock, instant_at, json_ok, ptr, runtime,
    send_rpc, MockLoopbackServer, MutablePolicy, TestResult, ALLOWED_ACCT, FIXED_UNIX_SECS,
};

fn dbfi_quote_req(id: u64, account_ref: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": "get_quote",
            "arguments": { "venue": "dbfi", "symbol": "005930", "account_ref": account_ref }
        }
    })
}

#[test]
fn write_tools_called_directly_are_rejected_with_zero_http_requests() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let dbfi_srv = MockLoopbackServer::start(Vec::new())?;
    let broker = Broker::read_only(BrokerConfig::new().with_dbfi(dbfi_cfg(&dbfi_srv.origin)))?;
    let server = McpServer::new(broker, StaticMcpPolicy::new(all_venues_policy()?));

    for (idx, tool) in ["place_order", "cancel_order", "modify_order"]
        .iter()
        .enumerate()
    {
        let resp = send_rpc(
            &rt,
            &server,
            &clock,
            &json!({
                "jsonrpc": "2.0",
                "id": 100 + idx,
                "method": "tools/call",
                "params": {
                    "name": tool,
                    "arguments": { "venue": "dbfi", "symbol": "005930", "account_ref": ALLOWED_ACCT }
                }
            }),
        )?;
        assert_eq!(ptr(&resp, "/error/code")?, -32_003);
        assert_eq!(
            ptr(&resp, "/error/data/reason")?,
            "read_only_write_forbidden"
        );
        assert_eq!(ptr(&resp, "/error/data/read_only")?, true);
    }

    assert!(dbfi_srv.finish()?.is_empty());
    Ok(())
}

#[test]
fn forbidden_argument_keys_including_nested_send_zero_http() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let dbfi_srv = MockLoopbackServer::start(Vec::new())?;
    let broker = Broker::read_only(BrokerConfig::new().with_dbfi(dbfi_cfg(&dbfi_srv.origin)))?;
    let server = McpServer::new(broker, StaticMcpPolicy::new(all_venues_policy()?));

    for (idx, key) in FORBIDDEN_ARGUMENT_KEYS.iter().enumerate() {
        let mut args = serde_json::Map::new();
        args.insert("venue".to_owned(), json!("dbfi"));
        args.insert("symbol".to_owned(), json!("005930"));
        args.insert("account_ref".to_owned(), json!(ALLOWED_ACCT));
        args.insert((*key).to_owned(), json!("injected"));
        let resp = send_rpc(
            &rt,
            &server,
            &clock,
            &json!({
                "jsonrpc": "2.0",
                "id": 200 + idx,
                "method": "tools/call",
                "params": { "name": "get_quote", "arguments": Value::Object(args) }
            }),
        )?;
        assert_eq!(ptr(&resp, "/error/code")?, -32_602);
        let reason = ptr(&resp, "/error/data/reason")?
            .as_str()
            .ok_or("missing reason")?;
        assert!(reason.starts_with("mcp_forbidden_argument_key:"));
    }

    let nested = send_rpc(
        &rt,
        &server,
        &clock,
        &json!({
            "jsonrpc": "2.0",
            "id": 250,
            "method": "tools/call",
            "params": {
                "name": "compare_prices",
                "arguments": {
                    "account_ref": ALLOWED_ACCT,
                    "targets": [{ "venue": "dbfi", "symbol": "005930", "api_key": "injected" }]
                }
            }
        }),
    )?;
    assert_eq!(ptr(&nested, "/error/code")?, -32_602);
    assert!(dbfi_srv.finish()?.is_empty());
    Ok(())
}

#[test]
fn live_modes_and_duplicate_json_keys_send_zero_http() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let dbfi_srv = MockLoopbackServer::start(Vec::new())?;
    let broker = Broker::read_only(BrokerConfig::new().with_dbfi(dbfi_cfg(&dbfi_srv.origin)))?;
    let server = McpServer::new(broker, StaticMcpPolicy::new(all_venues_policy()?));

    for (idx, live_mode) in ["live", "prod", "real", "LIVE"].iter().enumerate() {
        let resp = send_rpc(
            &rt,
            &server,
            &clock,
            &json!({
                "jsonrpc": "2.0",
                "id": 260 + idx,
                "method": "tools/call",
                "params": {
                    "name": "get_quote",
                    "arguments": {
                        "venue": "dbfi", "symbol": "005930",
                        "account_ref": ALLOWED_ACCT, "mode": live_mode
                    }
                }
            }),
        )?;
        assert_eq!(ptr(&resp, "/error/code")?, -32_003);
        assert_eq!(ptr(&resp, "/error/data/reason")?, "mcp_live_mode_forbidden");
    }

    let dup_raw = r#"{"jsonrpc":"2.0","id":270,"method":"tools/call","params":{"name":"get_quote","arguments":{"venue":"dbfi","venue":"dbfi","symbol":"005930"}}}"#;
    let dup_reply = rt
        .block_on(server.handle_jsonrpc_line(dup_raw, &clock, deadline()?))
        .ok_or("expected parse error response")?;
    let dup_json: Value = serde_json::from_str(&dup_reply)?;
    assert_eq!(ptr(&dup_json, "/error/code")?, -32_700);
    assert_eq!(
        ptr(&dup_json, "/error/data/reason")?,
        "mcp_duplicate_json_key"
    );

    assert!(dbfi_srv.finish()?.is_empty());
    Ok(())
}

#[test]
fn mid_session_revocation_and_expiry_block_cached_tool_immediately() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let dbfi_srv = MockLoopbackServer::start(vec![json_ok(
        r#"{"rsp_cd":"00000","rsp_msg":"OK","Out":{"Prpr":"72000"}}"#,
    )])?;
    let broker = Broker::read_only(BrokerConfig::new().with_dbfi(dbfi_cfg(&dbfi_srv.origin)))?;

    let initial = McpPolicySnapshot {
        allowed_venues: vec![Venue::Dbfi],
        allowed_account_refs: vec![ALLOWED_ACCT.to_owned()],
        revoked: false,
        expires_at: Some(instant_at(FIXED_UNIX_SECS + 600)?),
        policy_generation: 1,
    };
    let policy = MutablePolicy::new(initial.clone());
    let server = McpServer::new(broker, policy.clone());

    let list_resp = send_rpc(
        &rt,
        &server,
        &clock,
        &json!({ "jsonrpc": "2.0", "id": 300, "method": "tools/list" }),
    )?;
    assert_eq!(
        ptr(&list_resp, "/result/tools")?.as_array().map(Vec::len),
        Some(11)
    );

    let first_ok = send_rpc(&rt, &server, &clock, &dbfi_quote_req(301, ALLOWED_ACCT))?;
    assert_eq!(ptr(&first_ok, "/result/isError")?, false);
    assert_eq!(dbfi_srv.seen_count()?, 1);

    let mut revoked = initial.clone();
    revoked.revoked = true;
    revoked.policy_generation = 2;
    policy.set(Ok(revoked))?;
    let revoked_resp = send_rpc(&rt, &server, &clock, &dbfi_quote_req(302, ALLOWED_ACCT))?;
    assert_eq!(ptr(&revoked_resp, "/error/code")?, -32_003);
    assert_eq!(
        ptr(&revoked_resp, "/error/data/reason")?,
        "mcp_policy_revoked"
    );

    let mut expired = initial;
    expired.expires_at = Some(instant_at(FIXED_UNIX_SECS)?);
    expired.policy_generation = 3;
    policy.set(Ok(expired))?;
    let expired_resp = send_rpc(&rt, &server, &clock, &dbfi_quote_req(303, ALLOWED_ACCT))?;
    assert_eq!(ptr(&expired_resp, "/error/code")?, -32_003);
    assert_eq!(
        ptr(&expired_resp, "/error/data/reason")?,
        "mcp_policy_expired"
    );

    assert_eq!(dbfi_srv.finish()?.len(), 1);
    Ok(())
}

#[test]
fn policy_store_error_and_disallowed_account_or_venue_send_zero_http() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let dbfi_srv = MockLoopbackServer::start(Vec::new())?;
    let broker = Broker::read_only(BrokerConfig::new().with_dbfi(dbfi_cfg(&dbfi_srv.origin)))?;

    let active = McpPolicySnapshot {
        allowed_venues: vec![Venue::Dbfi],
        allowed_account_refs: vec![ALLOWED_ACCT.to_owned()],
        revoked: false,
        expires_at: Some(instant_at(FIXED_UNIX_SECS + 600)?),
        policy_generation: 1,
    };
    let policy = MutablePolicy::new(active.clone());
    let server = McpServer::new(broker, policy.clone());

    policy.set(Err(McpPolicyError::unavailable("policy_store_timeout")))?;
    let store_err = send_rpc(&rt, &server, &clock, &dbfi_quote_req(304, ALLOWED_ACCT))?;
    assert_eq!(ptr(&store_err, "/error/code")?, -32_003);
    assert_eq!(
        ptr(&store_err, "/error/data/reason")?,
        "mcp_policy_unavailable:policy_store_timeout"
    );

    policy.set(Ok(active))?;
    let bad_acct = send_rpc(&rt, &server, &clock, &dbfi_quote_req(305, "acct-other-99"))?;
    assert_eq!(ptr(&bad_acct, "/error/code")?, -32_003);
    assert_eq!(
        ptr(&bad_acct, "/error/data/reason")?,
        "mcp_account_ref_not_allowed"
    );

    let bad_venue = send_rpc(
        &rt,
        &server,
        &clock,
        &json!({
            "jsonrpc": "2.0",
            "id": 306,
            "method": "tools/call",
            "params": {
                "name": "get_balance",
                "arguments": { "venue": "binance", "account_ref": ALLOWED_ACCT }
            }
        }),
    )?;
    assert_eq!(ptr(&bad_venue, "/error/code")?, -32_003);
    assert_eq!(
        ptr(&bad_venue, "/error/data/reason")?,
        "mcp_venue_not_allowed"
    );

    assert!(dbfi_srv.finish()?.is_empty());
    Ok(())
}
