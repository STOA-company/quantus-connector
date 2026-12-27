use qb_types::{Observed, Secret};
use quantus_connector::{Broker, BrokerConfig, Market, McpServer, Mode, NhConfig, StaticMcpPolicy};
use serde_json::json;

use crate::{
    mcp_helpers::{
        assert_mcp_writes_and_live_blocked, nh_policy, nh_policy_with_refs, ptr, send_rpc,
        summary_mixed_orders_replies, summary_with_orders_replies, tool_call_req,
    },
    schemas::{
        NhEnvelope, NhKrBalanceOutput0, NhKrOrderRow, NhKrPositionRow, NhKrQuoteOutput0,
        NhKrSellableOutput0, NhWireVal,
    },
    server::{
        deadline, fixed_clock, instant_at, json_paged, json_reply, nh_config, nh_creds,
        nh_scope_for, runtime, MockLoopbackServer, TestResult, FIXED_UNIX_SECS, TEST_ACCOUNT_NO,
        TEST_ACCOUNT_REF,
    },
};

#[test]
fn nh_mcp_configured_quote_balance_and_capabilities() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let srv = MockLoopbackServer::start(vec![
        json_reply(
            200,
            &NhEnvelope::ok_out0(NhKrQuoteOutput0::last("005930", NhWireVal::Int(72_500))),
        )?,
        json_paged(
            &NhEnvelope::with_outputs(
                "00000",
                NhKrBalanceOutput0::summary("4000000", "3500000", None, "0"),
                Vec::<NhKrPositionRow>::new(),
            ),
            "N",
            None,
        )?,
    ])?;

    let broker = Broker::read_only(BrokerConfig::new().with_nh(nh_config(&srv.origin)?))?;
    let server = McpServer::new(broker, StaticMcpPolicy::new(nh_policy()?));

    let caps = send_rpc(
        &rt,
        &server,
        &clock,
        &tool_call_req(1, "get_capabilities", json!({"venue": "nh"})),
    )?;
    assert_eq!(ptr(&caps, "/result/isError")?, false);
    assert_eq!(
        ptr(&caps, "/result/structuredContent/venues/0/venue")?,
        "nh"
    );
    assert_eq!(
        ptr(&caps, "/result/structuredContent/venues/0/read_only")?,
        true
    );
    assert_eq!(
        ptr(
            &caps,
            "/result/structuredContent/venues/0/write_tools_registered"
        )?,
        0
    );

    let q = send_rpc(
        &rt,
        &server,
        &clock,
        &tool_call_req(
            2,
            "get_quote",
            json!({"venue": "nh", "symbol": "005930", "market": "kr", "product": "stock", "account_ref": TEST_ACCOUNT_REF, "mode": "demo"}),
        ),
    )?;
    assert_eq!(ptr(&q, "/result/isError")?, false);
    assert_eq!(ptr(&q, "/result/structuredContent/price")?, "72500");

    let bal = send_rpc(
        &rt,
        &server,
        &clock,
        &tool_call_req(
            3,
            "get_balance",
            json!({"venue": "nh", "market": "kr", "product": "stock", "account_ref": TEST_ACCOUNT_REF, "mode": "demo"}),
        ),
    )?;
    assert_eq!(ptr(&bal, "/result/isError")?, false);
    assert_eq!(
        ptr(&bal, "/result/structuredContent/entries/0/free")?,
        "3500000"
    );

    assert_mcp_writes_and_live_blocked(&rt, &server, &clock)?;
    assert_eq!(srv.finish()?.len(), 2);
    Ok(())
}

#[test]
fn nh_mcp_configured_positions_and_orders() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let srv = MockLoopbackServer::start(vec![
        json_paged(
            &NhEnvelope::with_outputs(
                "00000",
                NhKrBalanceOutput0::default(),
                vec![NhKrPositionRow::new(
                    "005930",
                    Some("Samsung"),
                    "5",
                    "70000",
                    "72500",
                    "362500",
                )],
            ),
            "N",
            None,
        )?,
        json_reply(
            200,
            &NhEnvelope::ok_out0(NhKrSellableOutput0 {
                iem_cd: "005930",
                sll_pbl_qty: "5",
            }),
        )?,
        json_paged(
            &NhEnvelope::ok_out1(vec![NhKrOrderRow::kr_limit(
                "90011",
                "005930",
                "매수",
                ["5", "2", "0", "3"],
                "72000",
                None,
            )]),
            "N",
            None,
        )?,
    ])?;

    let broker = Broker::read_only(BrokerConfig::new().with_nh(nh_config(&srv.origin)?))?;
    let server = McpServer::new(broker, StaticMcpPolicy::new(nh_policy()?));

    let pos = send_rpc(
        &rt,
        &server,
        &clock,
        &tool_call_req(
            1,
            "get_positions",
            json!({"venue": "nh", "market": "kr", "product": "stock", "account_ref": TEST_ACCOUNT_REF, "mode": "demo"}),
        ),
    )?;
    assert_eq!(ptr(&pos, "/result/isError")?, false);
    assert_eq!(
        ptr(&pos, "/result/structuredContent/positions/0/sellable")?,
        "5"
    );

    let ord = send_rpc(
        &rt,
        &server,
        &clock,
        &tool_call_req(
            2,
            "list_orders",
            json!({"venue": "nh", "market": "kr", "product": "stock", "account_ref": TEST_ACCOUNT_REF, "mode": "demo"}),
        ),
    )?;
    assert_eq!(ptr(&ord, "/result/isError")?, false);
    assert_eq!(
        ptr(&ord, "/result/structuredContent/orders/0/order_id")?,
        "itg:90011"
    );
    assert_eq!(srv.finish()?.len(), 3);
    Ok(())
}

#[test]
fn nh_mcp_account_ref_mismatch_blocks_balance_positions_orders_with_zero_http() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let srv = MockLoopbackServer::start(vec![])?;

    let other_ref = "acct-nh-other-99";
    let policy = nh_policy_with_refs(vec![TEST_ACCOUNT_REF, other_ref])?;
    let broker = Broker::read_only(BrokerConfig::new().with_nh(nh_config(&srv.origin)?))?;
    let server = McpServer::new(broker, StaticMcpPolicy::new(policy));

    for (id, tool) in [
        (10, "get_balance"),
        (11, "get_positions"),
        (12, "list_orders"),
        (13, "get_portfolio_summary"),
    ] {
        let resp = send_rpc(
            &rt,
            &server,
            &clock,
            &tool_call_req(
                id,
                tool,
                json!({"venue": "nh", "market": "kr", "product": "stock", "account_ref": other_ref, "mode": "demo"}),
            ),
        )?;
        assert_eq!(ptr(&resp, "/result/isError")?, true);
        assert_eq!(ptr(&resp, "/result/structuredContent/status")?, "unknown");
        assert_eq!(
            ptr(&resp, "/result/structuredContent/reason")?,
            "nh_account_ref_mismatch"
        );
    }

    let exp = instant_at(FIXED_UNIX_SECS + 3_600)?;
    let unbound_cfg = NhConfig::new(
        &srv.origin,
        Secret::new(TEST_ACCOUNT_NO.to_owned()),
        nh_creds(Some(exp)),
    );
    let direct_broker = Broker::read_only(BrokerConfig::new().with_nh(unbound_cfg))?;
    let wrong_scope = nh_scope_for(other_ref, Market::Kr, Mode::Demo);
    assert!(matches!(
        rt.block_on(direct_broker.balances(&wrong_scope, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_account_ref_mismatch"
    ));
    assert!(matches!(
        rt.block_on(direct_broker.nh_positions(&wrong_scope, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_account_ref_mismatch"
    ));
    assert!(matches!(
        rt.block_on(direct_broker.nh_orders(&wrong_scope, None, None, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_account_ref_mismatch"
    ));
    assert!(matches!(
        rt.block_on(direct_broker.nh_verify_account(&wrong_scope, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_account_ref_mismatch"
    ));

    assert_eq!(srv.finish()?.len(), 0);
    Ok(())
}

#[test]
fn nh_mcp_portfolio_summary_excludes_filled_and_cancelled_orders() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let srv = MockLoopbackServer::start(summary_mixed_orders_replies()?)?;

    let broker = Broker::read_only(BrokerConfig::new().with_nh(nh_config(&srv.origin)?))?;
    let server = McpServer::new(broker, StaticMcpPolicy::new(nh_policy()?));

    let summary = send_rpc(
        &rt,
        &server,
        &clock,
        &tool_call_req(
            20,
            "get_portfolio_summary",
            json!({"venue": "nh", "market": "kr", "product": "stock", "account_ref": TEST_ACCOUNT_REF, "mode": "demo"}),
        ),
    )?;
    assert_eq!(ptr(&summary, "/result/isError")?, false);
    assert_eq!(
        ptr(&summary, "/result/structuredContent/open_orders/status")?,
        "ok"
    );
    let items = ptr(&summary, "/result/structuredContent/open_orders/items")?
        .as_array()
        .ok_or("open_orders.items must be an array")?;
    assert_eq!(items.len(), 2);
    assert_eq!(
        ptr(
            &summary,
            "/result/structuredContent/open_orders/items/0/order_id"
        )?,
        "itg:0010001"
    );
    assert_eq!(
        ptr(
            &summary,
            "/result/structuredContent/open_orders/items/0/status"
        )?,
        "open"
    );
    assert_eq!(
        ptr(
            &summary,
            "/result/structuredContent/open_orders/items/1/order_id"
        )?,
        "itg:0010004"
    );
    assert_eq!(
        ptr(
            &summary,
            "/result/structuredContent/open_orders/items/1/status"
        )?,
        "partial"
    );
    assert_eq!(srv.finish()?.len(), 3);
    Ok(())
}

#[test]
fn nh_mcp_portfolio_summary_fails_closed_on_unknown_order_status() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let open = NhKrOrderRow::kr_limit(
        "0020001",
        "005930",
        "매수",
        ["10", "0", "0", "10"],
        "72000",
        None,
    );
    // Partially cancelled order with remaining > 0 classifies as NhOrderLifecycleStatus::Unknown.
    let unknown_row = NhKrOrderRow::kr_limit(
        "0020002",
        "005930",
        "매수",
        ["10", "0", "4", "6"],
        "72000",
        None,
    );
    let srv = MockLoopbackServer::start(summary_with_orders_replies(vec![open, unknown_row])?)?;

    let broker = Broker::read_only(BrokerConfig::new().with_nh(nh_config(&srv.origin)?))?;
    let server = McpServer::new(broker, StaticMcpPolicy::new(nh_policy()?));

    let summary = send_rpc(
        &rt,
        &server,
        &clock,
        &tool_call_req(
            21,
            "get_portfolio_summary",
            json!({"venue": "nh", "market": "kr", "product": "stock", "account_ref": TEST_ACCOUNT_REF, "mode": "demo"}),
        ),
    )?;
    assert_eq!(ptr(&summary, "/result/isError")?, false);
    assert_eq!(
        ptr(&summary, "/result/structuredContent/open_orders/status")?,
        "unknown"
    );
    assert_eq!(
        ptr(&summary, "/result/structuredContent/open_orders/reason")?,
        "nh_open_orders_status_unknown"
    );
    assert_eq!(srv.finish()?.len(), 3);
    Ok(())
}

#[test]
fn nh_mcp_portfolio_summary_fails_closed_on_control_char_can_qty() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    for (id, bad_can_qty) in [(22_u64, "\n"), (23_u64, "\u{0085}")] {
        let row = NhKrOrderRow::kr_limit(
            "0020003",
            "005930",
            "매수",
            ["10", "0", bad_can_qty, "10"],
            "72000",
            None,
        );
        let srv = MockLoopbackServer::start(summary_with_orders_replies(vec![row])?)?;
        let broker = Broker::read_only(BrokerConfig::new().with_nh(nh_config(&srv.origin)?))?;
        let server = McpServer::new(broker, StaticMcpPolicy::new(nh_policy()?));

        let summary = send_rpc(
            &rt,
            &server,
            &clock,
            &tool_call_req(
                id,
                "get_portfolio_summary",
                json!({"venue": "nh", "market": "kr", "product": "stock", "account_ref": TEST_ACCOUNT_REF, "mode": "demo"}),
            ),
        )?;
        assert_eq!(ptr(&summary, "/result/isError")?, false);
        assert_eq!(
            ptr(&summary, "/result/structuredContent/open_orders/status")?,
            "unknown"
        );
        assert_eq!(
            ptr(&summary, "/result/structuredContent/open_orders/reason")?,
            "nh_invalid_decimal_can_qty"
        );
        assert!(summary
            .pointer("/result/structuredContent/open_orders/items")
            .is_none());
        assert_eq!(srv.finish()?.len(), 3);
    }
    Ok(())
}
