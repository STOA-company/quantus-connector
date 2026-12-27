use qb_types::{time::UtcInstant, Observed};
use quantus_connector::{
    Broker, BrokerConfig, ConnectorError, KbConfig, KbEnv, Market, McpPolicySnapshot, McpServer,
    Mode, StaticMcpPolicy, Venue, KB_PROD_BASE_URL,
};
use serde_json::{json, Value};
use time::OffsetDateTime;

use crate::server::{
    clock, creds, deadline, kb_ok, kb_raw_json, kr_cfg, kr_inst, runtime, scope, us_inst,
    MockKbServer, MockReply, TestResult, FIXED_UNIX_SECS, TEST_ACCOUNT, TEST_APP_KEY, TEST_TOKEN,
};

fn ptr<'a>(val: &'a Value, path: &str) -> Result<&'a Value, String> {
    val.pointer(path)
        .ok_or_else(|| format!("missing pointer {path} in {val}"))
}

#[test]
fn prod_env_header_ip_and_redaction_guards_zero_http() -> TestResult {
    // Credentials Debug never leaks app_key or token (Secret redacted).
    let dbg_str = format!("{:?}", creds());
    assert!(dbg_str.contains("[REDACTED]"));
    assert!(!dbg_str.contains(TEST_APP_KEY));
    assert!(!dbg_str.contains(TEST_TOKEN));

    // Prod env and production host blocked at Layers 1-2 with 0 HTTP.
    let prod_cfg = KbConfig::prod(TEST_ACCOUNT, creds());
    assert_eq!(prod_cfg.base_url, KB_PROD_BASE_URL);
    assert_eq!(KbEnv::prod_base_url(), KB_PROD_BASE_URL);
    assert!(prod_cfg.env.is_prod());
    assert_eq!(
        Broker::read_only(BrokerConfig::new().with_kb(prod_cfg)).err(),
        Some(ConnectorError::Unsupported {
            reason: "kb_live_mode_forbidden".to_owned()
        })
    );
    assert_eq!(
        Broker::read_only(BrokerConfig::new().with_kb(KbConfig::mock(
            KB_PROD_BASE_URL,
            TEST_ACCOUNT,
            creds(),
        )))
        .err(),
        Some(ConnectorError::Unsupported {
            reason: "kb_live_mode_forbidden".to_owned()
        })
    );

    // Invalid header_ip / header_mac blocked at construction.
    for bad_ip in [
        "",
        " ",
        "not-an-ip",
        "::1",
        "127.0.0.1/24",
        "127.0.0.1,127.0.0.1",
    ] {
        assert!(Broker::read_only(
            BrokerConfig::new().with_kb(kr_cfg("http://127.0.0.1:18080").with_header_ip(bad_ip))
        )
        .is_err());
    }
    assert!(Broker::read_only(
        BrokerConfig::new().with_kb(kr_cfg("http://127.0.0.1:18080").with_header_mac("not-a-mac"))
    )
    .is_err());
    Ok(())
}

#[test]
fn live_mode_blocked_zero_http_across_all_read_methods() -> TestResult {
    let (rt, clk, dl) = (runtime()?, clock()?, deadline()?);
    let srv = MockKbServer::start(Vec::new())?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(kr_cfg(&srv.origin)))?;

    let live_sc = scope(Market::Kr, Mode::Live);
    let expected = Some(ConnectorError::Unsupported {
        reason: "kb_live_mode_forbidden".to_owned(),
    });
    assert_eq!(
        rt.block_on(broker.quote(&live_sc, &kr_inst("005930")?, &clk, dl))
            .err(),
        expected
    );
    assert_eq!(
        rt.block_on(broker.balances(&live_sc, &clk, dl)).err(),
        expected
    );
    assert_eq!(
        rt.block_on(broker.kb_positions(&live_sc, &clk, dl)).err(),
        expected
    );
    assert_eq!(
        rt.block_on(broker.kb_orders(&live_sc, None, &clk, dl))
            .err(),
        expected
    );
    assert_eq!(
        rt.block_on(broker.kb_sellable_quantity(&live_sc, "005930", &clk, dl))
            .err(),
        expected
    );
    assert_eq!(
        rt.block_on(broker.kb_orderable_cash(&live_sc, "005930", dl))
            .err(),
        expected
    );
    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 0);
    Ok(())
}

#[test]
fn overseas_account_redirect_dup_key_and_drop_tcp_guards() -> TestResult {
    let (rt, clk, dl) = (runtime()?, clock()?, deadline()?);
    let srv = MockKbServer::start(vec![
        MockReply::Redirect {
            status: 302,
            location: "http://127.0.0.1:1/never".to_owned(),
        },
        kb_raw_json(
            200,
            r#"{"dataHeader":{"resultCode":"200","processFlag":"A"},"dataBody":{"now_prc":"70000","now_prc":"71000"}}"#,
        ),
        MockReply::DropTcp,
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(kr_cfg(&srv.origin)))?;

    assert_eq!(
        rt.block_on(broker.quote(
            &scope(Market::Us, Mode::Demo),
            &us_inst("AAPL", "NASDAQ")?,
            &clk,
            dl
        )),
        Err(ConnectorError::Unsupported {
            reason: "kb_overseas_disabled".to_owned()
        })
    );
    let mut wrong_acct = scope(Market::Kr, Mode::Demo);
    wrong_acct.account_ref = "acct-other-99".to_owned();
    assert_eq!(
        rt.block_on(broker.quote(&wrong_acct, &kr_inst("005930")?, &clk, dl)),
        Err(ConnectorError::InvalidConfig {
            reason: "kb_account_binding_mismatch".to_owned()
        })
    );

    let kr_sc = scope(Market::Kr, Mode::Demo);
    let inst = kr_inst("005930")?;
    assert_eq!(
        rt.block_on(broker.quote(&kr_sc, &inst, &clk, dl))?,
        Observed::Unknown {
            reason: "kb_redirect_forbidden".to_owned()
        }
    );
    assert_eq!(
        rt.block_on(broker.quote(&kr_sc, &inst, &clk, dl))?,
        Observed::Unknown {
            reason: "kb_duplicate_json_key".to_owned()
        }
    );
    assert!(matches!(
        rt.block_on(broker.quote(&kr_sc, &inst, &clk, dl))?,
        Observed::Unknown { .. }
    ));
    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 3);
    assert!(reqs.iter().all(|r| !r.is_write_tr()));
    Ok(())
}

fn build_mcp_server(
    origin: &str,
) -> Result<McpServer<StaticMcpPolicy>, Box<dyn std::error::Error>> {
    let broker = Broker::read_only(BrokerConfig::new().with_kb(kr_cfg(origin)))?;
    let expiry = OffsetDateTime::from_unix_timestamp(FIXED_UNIX_SECS + 3600)?;
    let policy = McpPolicySnapshot {
        allowed_venues: vec![Venue::Kb],
        allowed_account_refs: vec![TEST_ACCOUNT.to_owned()],
        revoked: false,
        expires_at: Some(UtcInstant::from_offset(expiry)?),
        policy_generation: 1,
    };
    Ok(McpServer::new(broker, StaticMcpPolicy::new(policy)))
}

fn send_mcp_rpc(
    rt: &tokio::runtime::Runtime,
    server: &McpServer<StaticMcpPolicy>,
    clk: &qb_types::time::FixedClock,
    dl: qb_types::time::Deadline,
    payload: Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    let line = rt
        .block_on(server.handle_jsonrpc_line(&payload.to_string(), clk, dl))
        .ok_or("missing mcp reply")?;
    Ok(serde_json::from_str(&line)?)
}

#[test]
fn mcp_stdio_kb_capabilities_and_zero_write_tools() -> TestResult {
    let (rt, clk, dl) = (runtime()?, clock()?, deadline()?);
    let srv = MockKbServer::start(Vec::new())?;
    let server = build_mcp_server(&srv.origin)?;
    let call = |id: u64, name: &str, args: Value| {
        send_mcp_rpc(
            &rt,
            &server,
            &clk,
            dl,
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": args }}),
        )
    };

    let listed = send_mcp_rpc(
        &rt,
        &server,
        &clk,
        dl,
        json!({"jsonrpc": "2.0", "id": 0, "method": "tools/list", "params": {}}),
    )?;
    let tools = ptr(&listed, "/result/tools")?
        .as_array()
        .ok_or("tools not array")?;
    assert!(tools.iter().all(|t| !matches!(
        t.get("name").and_then(Value::as_str),
        Some("place_order" | "cancel_order")
    )));

    let caps = call(1, "get_capabilities", json!({ "venue": "kb" }))?;
    let kb_cap = ptr(&caps, "/result/structuredContent/venues/0")?;
    assert_eq!(ptr(kb_cap, "/configured")?, true);
    assert_eq!(ptr(kb_cap, "/read_only")?, true);
    assert_eq!(ptr(kb_cap, "/write_tools_registered")?, 0);
    assert!(kb_cap.to_string().contains("kb_overseas_disabled"));

    let execs = call(
        2,
        "get_executions",
        json!({ "venue": "kb", "account_ref": TEST_ACCOUNT }),
    )?;
    assert_eq!(
        ptr(&execs, "/result/structuredContent/reason")?,
        "kb_executions_require_reconcile_ledger"
    );
    let rules = call(
        3,
        "get_rules",
        json!({ "venue": "kb", "account_ref": TEST_ACCOUNT }),
    )?;
    assert_eq!(
        ptr(&rules, "/result/structuredContent/reason")?,
        "kb_rules_not_supported"
    );
    assert_eq!(srv.finish()?.len(), 0);
    Ok(())
}

#[test]
fn mcp_stdio_wires_configured_kb_read_only_quote_and_portfolio() -> TestResult {
    let (rt, clk, dl) = (runtime()?, clock()?, deadline()?);
    let srv = MockKbServer::start(vec![
        kb_ok(json!({"now_prc": "70500", "ulmt_prc": "91000", "llmt_prc": "49000"})),
        kb_ok(json!({"ordr_psbl_csh": "2500000"})),
        kb_ok(json!({"grid_cnt1": "0", "tl_data_cnt": "0", "Record1": []})),
        kb_ok(json!({"grid_cnt1": "0", "tl_data_cnt": "0", "Record1": []})),
        kb_ok(json!({
            "grid_cnt1": "1", "nxt_key": "",
            "Record1": [{
                "ordr_no": "0008901", "stnd_is_no": "005930", "ordr_q": "2",
                "tl_ccls_q": "0", "nccls_q": "2", "ordr_uprc": "70500", "ccls_uprc": "0"
            }]
        })),
    ])?;
    let server = build_mcp_server(&srv.origin)?;
    let call = |id: u64, name: &str, args: Value| {
        send_mcp_rpc(
            &rt,
            &server,
            &clk,
            dl,
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": name, "arguments": args }}),
        )
    };

    let q = call(
        1,
        "get_quote",
        json!({ "venue": "kb", "symbol": "005930", "account_ref": TEST_ACCOUNT }),
    )?;
    assert_eq!(ptr(&q, "/result/structuredContent/price")?, "70500");

    let summary = call(
        2,
        "get_portfolio_summary",
        json!({ "venue": "kb", "account_ref": TEST_ACCOUNT }),
    )?;
    assert_eq!(
        ptr(&summary, "/result/structuredContent/balance/entries/0/free")?,
        "2500000"
    );
    assert_eq!(
        ptr(
            &summary,
            "/result/structuredContent/open_orders/items/0/order_id"
        )?,
        "0008901"
    );

    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 5);
    assert!(reqs.iter().all(|r| !r.is_write_tr()));
    Ok(())
}

#[test]
fn mcp_portfolio_summary_excludes_terminal_kb_orders() -> TestResult {
    let (rt, clk, dl) = (runtime()?, clock()?, deadline()?);
    let srv = MockKbServer::start(vec![
        kb_ok(json!({"ordr_psbl_csh": "2500000"})),
        kb_ok(json!({"grid_cnt1": "0", "tl_data_cnt": "0", "Record1": []})),
        kb_ok(json!({"grid_cnt1": "0", "tl_data_cnt": "0", "Record1": []})),
        kb_ok(json!({
            "grid_cnt1": "4", "nxt_key": "",
            "Record1": [
                {
                    "ordr_no": "0008901", "stnd_is_no": "005930", "ordr_q": "2",
                    "tl_ccls_q": "0", "nccls_q": "2", "ordr_uprc": "70500", "ccls_uprc": "0"
                },
                {
                    "ordr_no": "0008902", "stnd_is_no": "005930", "ordr_q": "3",
                    "tl_ccls_q": "3", "nccls_q": "0", "ordr_uprc": "70500", "ccls_uprc": "70500"
                },
                {
                    "ordr_no": "0008903", "stnd_is_no": "005930", "ordr_q": "4",
                    "tl_ccls_q": "1", "nccls_q": "0", "ordr_uprc": "70500", "ccls_uprc": "70500"
                },
                {
                    "ordr_no": "0008904", "orgn_ordr_no": "0008903", "stnd_is_no": "005930",
                    "ordr_q": "3", "cncl_q": "3", "tl_ccls_q": "0", "nccls_q": "0",
                    "ordr_st_nm": "취소확인", "rfsl_rsn_nm": "", "crct_q": "0"
                }
            ]
        })),
    ])?;
    let server = build_mcp_server(&srv.origin)?;
    let summary = send_mcp_rpc(
        &rt,
        &server,
        &clk,
        dl,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "get_portfolio_summary",
                "arguments": { "venue": "kb", "account_ref": TEST_ACCOUNT }
            }
        }),
    )?;
    assert_eq!(
        ptr(&summary, "/result/structuredContent/open_orders/status")?,
        "ok"
    );
    let items = ptr(&summary, "/result/structuredContent/open_orders/items")?
        .as_array()
        .ok_or("open_orders.items not array")?;
    assert_eq!(items.len(), 1);
    let only = items.first().ok_or("missing open order item")?;
    assert_eq!(ptr(only, "/order_id")?, "0008901");
    assert_eq!(ptr(only, "/status")?, "open");

    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 4);
    assert!(reqs.iter().all(|r| !r.is_write_tr()));
    Ok(())
}
