use quantus_connector::{Broker, BrokerConfig, McpServer, StaticMcpPolicy};
use serde_json::{json, Value};

use crate::server::{
    all_venues_policy, bybit_cfg, dbfi_cfg, fixed_clock, json_ok, okx_cfg, ptr, runtime, send_rpc,
    toss_cfg, MockLoopbackServer, MockReply, TestResult, ALLOWED_ACCT,
};

fn tool_call(id: u64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    })
}

#[test]
fn get_rules_and_list_orders_route_through_okx_and_reject_unsupported_venues() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let okx_srv = MockLoopbackServer::start(vec![
        json_ok(
            r#"{"code":"0","msg":"","data":[{"acctLv":"3","posMode":"net_mode","perm":"read_only"}]}"#,
        ),
        json_ok(
            r#"{"code":"0","msg":"","data":[{"ordId":"ord-101","clOrdId":"cid101","instId":"BTC-USDT","state":"live","sz":"0.5","accFillSz":"0.1","avgPx":"60000"}]}"#,
        ),
        json_ok(r#"{"code":"0","msg":"","data":[]}"#),
    ])?;
    let dbfi_srv = MockLoopbackServer::start(Vec::new())?;
    let broker = Broker::read_only(
        BrokerConfig::new()
            .with_okx(okx_cfg(&okx_srv.origin))
            .with_dbfi(dbfi_cfg(&dbfi_srv.origin)),
    )?;
    let server = McpServer::new(broker, StaticMcpPolicy::new(all_venues_policy()?));

    let rules = send_rpc(
        &rt,
        &server,
        &clock,
        &tool_call(
            501,
            "get_rules",
            json!({ "venue": "okx", "account_ref": ALLOWED_ACCT }),
        ),
    )?;
    assert_eq!(ptr(&rules, "/result/isError")?, false);
    assert_eq!(ptr(&rules, "/result/structuredContent/account_level")?, "3");
    assert_eq!(
        ptr(&rules, "/result/structuredContent/spot_td_mode")?,
        "cross"
    );

    let orders = send_rpc(
        &rt,
        &server,
        &clock,
        &tool_call(
            502,
            "list_orders",
            json!({ "venue": "okx", "symbol": "BTC-USDT", "account_ref": ALLOWED_ACCT }),
        ),
    )?;
    assert_eq!(ptr(&orders, "/result/isError")?, false);
    assert_eq!(
        ptr(&orders, "/result/structuredContent/orders/0/order_id")?,
        "ord-101"
    );
    assert_eq!(
        ptr(&orders, "/result/structuredContent/orders/0/state")?,
        "live"
    );

    for (id, tool, extra) in [
        (
            503,
            "get_rules",
            json!({ "venue": "dbfi", "account_ref": ALLOWED_ACCT }),
        ),
        (
            504,
            "get_order_book",
            json!({ "venue": "dbfi", "symbol": "005930", "account_ref": ALLOWED_ACCT }),
        ),
        (
            505,
            "get_executions",
            json!({ "venue": "dbfi", "account_ref": ALLOWED_ACCT }),
        ),
    ] {
        let unsup = send_rpc(&rt, &server, &clock, &tool_call(id, tool, extra))?;
        assert_eq!(ptr(&unsup, "/result/isError")?, true);
        assert_eq!(
            ptr(&unsup, "/result/structuredContent/status")?,
            "unsupported"
        );
    }

    assert_eq!(okx_srv.finish()?.len(), 3);
    assert!(dbfi_srv.finish()?.is_empty());
    Ok(())
}

#[test]
fn portfolio_summary_and_positions_preserve_unknown_sections_without_empty_masking() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let toss_srv = MockLoopbackServer::start(vec![
        json_ok(r#"{"result":{"marketValue":{"amount":{"krw":"70000","usd":"0"}},"items":[]}}"#),
        json_ok(r#"{"result":{"currency":"KRW","cashBuyingPower":"250000"}}"#),
        MockReply::DropTcp,
        json_ok(r#"{"result":{"orders":[],"hasNext":false}}"#),
    ])?;
    let bybit_srv = MockLoopbackServer::start(Vec::new())?;
    let broker = Broker::read_only(
        BrokerConfig::new()
            .with_toss(toss_cfg(&toss_srv.origin, false))
            .with_bybit(bybit_cfg(&bybit_srv.origin)),
    )?;
    let server = McpServer::new(broker, StaticMcpPolicy::new(all_venues_policy()?));

    let summary = send_rpc(
        &rt,
        &server,
        &clock,
        &tool_call(
            510,
            "get_portfolio_summary",
            json!({ "venue": "toss", "market": "kr", "account_ref": ALLOWED_ACCT }),
        ),
    )?;
    assert_eq!(ptr(&summary, "/result/isError")?, false);
    let body = ptr(&summary, "/result/structuredContent")?;
    assert_eq!(ptr(body, "/balance/status")?, "ok");
    assert_eq!(ptr(body, "/balance/entries/0/free")?, "250000");
    assert_eq!(
        ptr(body, "/positions/status")?,
        "unknown",
        "disconnected positions fetch must be reported as unknown, never as empty list"
    );
    assert_eq!(ptr(body, "/open_orders/status")?, "ok");

    let bybit_spot_pos = send_rpc(
        &rt,
        &server,
        &clock,
        &tool_call(
            511,
            "get_positions",
            json!({
                "venue": "bybit", "market": "global", "product": "spot", "account_ref": ALLOWED_ACCT
            }),
        ),
    )?;
    assert_eq!(ptr(&bybit_spot_pos, "/result/isError")?, true);
    assert_eq!(
        ptr(&bybit_spot_pos, "/result/structuredContent/status")?,
        "unsupported"
    );
    assert_eq!(
        ptr(&bybit_spot_pos, "/result/structuredContent/reason")?,
        "bybit_positions_requires_linear"
    );

    assert_eq!(toss_srv.finish()?.len(), 4);
    assert!(bybit_srv.finish()?.is_empty());
    Ok(())
}
