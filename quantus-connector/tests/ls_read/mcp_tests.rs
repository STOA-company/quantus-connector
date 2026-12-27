use qb_types::{time::UtcInstant, Observed, Secret};
use quantus_connector::{
    Broker, BrokerConfig, LsConfig, LsOrdersQuery, LsUsVenue, Market, McpPolicyError,
    McpPolicyPort, McpPolicySnapshot, McpServer, Mode, Product, Scope, Venue,
};
use serde_json::{json, Value};
use time::OffsetDateTime;

use crate::{
    fixtures::{
        cosaq00102_us_orders, cosoq00201_us_balance, cspaq12200_balance, t0424_positions_page,
        t0425_orders_page, t1101_quote,
    },
    server::{
        assert_zero_write_calls, deadline, fixed_clock, json_ok, ls_cfg, runtime, us_page_done,
        MockLsServer, TestResult, ACCT_REF, FIXED_UNIX_SECS,
    },
};

pub(crate) struct StaticPolicy(McpPolicySnapshot);

impl McpPolicyPort for StaticPolicy {
    fn current_policy(&self) -> Result<McpPolicySnapshot, McpPolicyError> {
        Ok(self.0.clone())
    }
}

pub(crate) fn call_tool<P: McpPolicyPort>(
    rt: &tokio::runtime::Runtime,
    server: &McpServer<P>,
    id: u64,
    name: &str,
    arguments: Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    });
    let clk = fixed_clock()?;
    let line = rt
        .block_on(server.handle_jsonrpc_line(&req.to_string(), &clk, deadline()?))
        .ok_or("missing rpc reply")?;
    Ok(serde_json::from_str(&line)?)
}

fn assert_no_write_tools_and_ls_caps<P: McpPolicyPort>(
    rt: &tokio::runtime::Runtime,
    mcp: &McpServer<P>,
) -> TestResult {
    let list_req = json!({ "jsonrpc": "2.0", "id": 100, "method": "tools/list", "params": {} });
    let list_line = rt
        .block_on(mcp.handle_jsonrpc_line(&list_req.to_string(), &fixed_clock()?, deadline()?))
        .ok_or("missing tools/list reply")?;
    let list_val: Value = serde_json::from_str(&list_line)?;
    let tool_names: Vec<&str> = list_val
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .ok_or("missing tools array")?
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    assert!(!tool_names.contains(&"place_order"));
    assert!(!tool_names.contains(&"cancel_order"));

    let caps = call_tool(rt, mcp, 1, "get_capabilities", json!({"venue":"ls"}))?;
    assert_eq!(
        caps.pointer("/result/structuredContent/write_tools_registered"),
        Some(&json!(0))
    );
    assert_eq!(
        caps.pointer("/result/structuredContent/venues/0/configured"),
        Some(&json!(true))
    );
    assert_eq!(
        caps.pointer("/result/structuredContent/venues/0/read_only"),
        Some(&json!(true))
    );
    assert_eq!(
        caps.pointer("/result/structuredContent/venues/0/write_tools_registered"),
        Some(&json!(0))
    );
    Ok(())
}

#[test]
fn mcp_read_only_tools_serve_ls_without_write_tools() -> TestResult {
    let srv = MockLsServer::start(vec![
        json_ok(t1101_quote("72400", "72500")),
        json_ok(cspaq12200_balance(ACCT_REF)),
        us_page_done(t0424_positions_page(
            "",
            json!([{"expcode":"005930","hname":"삼성전자","janqty":4,"mdposqt":4,"pamt":70000,"price":72500,"appamt":290000}]),
        )),
        us_page_done(t0425_orders_page(
            "",
            json!([{"ordno":"8901","orgordno":"0","expcode":"005930","qty":5,"cheqty":0,"ordrem":5,"price":72500,"cfmqty":0}]),
        )),
        json_ok(cspaq12200_balance(ACCT_REF)),
        us_page_done(t0424_positions_page("", json!([]))),
        us_page_done(t0425_orders_page("", json!([]))),
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_ls(ls_cfg(&srv.origin)))?;
    let exp =
        UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(FIXED_UNIX_SECS + 3600)?)?;
    let policy = StaticPolicy(McpPolicySnapshot {
        allowed_venues: vec![Venue::Ls],
        allowed_account_refs: vec![ACCT_REF.to_owned()],
        revoked: false,
        expires_at: Some(exp),
        policy_generation: 1,
    });
    let (mcp, rt) = (McpServer::new(broker, policy), runtime()?);
    assert_no_write_tools_and_ls_caps(&rt, &mcp)?;

    let base =
        json!({"venue":"ls","account_ref":ACCT_REF,"market":"kr","product":"spot","mode":"paper"});
    let with_sym = json!({"venue":"ls","account_ref":ACCT_REF,"market":"kr","product":"spot","mode":"paper","symbol":"005930"});
    for (idx, (tool, args)) in [
        ("get_quote", with_sym),
        ("get_balance", base.clone()),
        ("get_positions", base.clone()),
        ("list_orders", base.clone()),
        ("get_portfolio_summary", base.clone()),
    ]
    .into_iter()
    .enumerate()
    {
        let reply = call_tool(&rt, &mcp, u64::try_from(idx + 2)?, tool, args)?;
        assert_eq!(
            reply.pointer("/result/structuredContent/status"),
            Some(&json!("ok")),
            "tool {tool} failed: {reply}"
        );
    }
    let rules = call_tool(&rt, &mcp, 9, "get_rules", base.clone())?;
    assert_eq!(
        rules.pointer("/result/structuredContent/reason"),
        Some(&json!("ls_rules_not_supported"))
    );
    let execs = call_tool(&rt, &mcp, 10, "get_executions", base)?;
    assert_eq!(
        execs.pointer("/result/structuredContent/reason"),
        Some(&json!("ls_executions_require_reconcile_ledger"))
    );
    let seen = srv.finish()?;
    assert_eq!(seen.len(), 7);
    assert_zero_write_calls(&seen);
    Ok(())
}

pub(crate) fn static_policy(
    allowed_account_refs: Vec<String>,
) -> Result<StaticPolicy, Box<dyn std::error::Error>> {
    let exp =
        UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(FIXED_UNIX_SECS + 3600)?)?;
    Ok(StaticPolicy(McpPolicySnapshot {
        allowed_venues: vec![Venue::Ls],
        allowed_account_refs,
        revoked: false,
        expires_at: Some(exp),
        policy_generation: 1,
    }))
}

pub(crate) fn us_order_row(
    ord_no: &str,
    org_ord_no: &str,
    ord_ptn: &str,
    qty: u64,
    exec: u64,
    unerc: u64,
    cnf: u64,
) -> Value {
    json!({
        "OrdNo": ord_no,
        "OrgOrdNo": org_ord_no,
        "OrdPtnCode": ord_ptn,
        "OrdMktCode": "82",
        "ShtnIsuNo": "AAPL",
        "CrcyCode": "USD",
        "OrdQty": qty,
        "AllExecQty": exec,
        "UnercQty": unerc,
        "CnfQty": cnf,
        "OvrsOrdPrc": if ord_ptn == "08" { "0" } else { "190.25" },
        "AcntNo": ACCT_REF,
    })
}

fn assert_mismatch_tools<P: McpPolicyPort>(
    rt: &tokio::runtime::Runtime,
    mcp: &McpServer<P>,
    account_ref: &str,
    market: &str,
    base_id: u64,
) -> TestResult {
    let args = json!({
        "venue": "ls",
        "account_ref": account_ref,
        "market": market,
        "product": "spot",
        "mode": "paper"
    });
    for (idx, tool) in [
        "get_balance",
        "get_positions",
        "list_orders",
        "get_portfolio_summary",
    ]
    .into_iter()
    .enumerate()
    {
        let reply = call_tool(rt, mcp, base_id + u64::try_from(idx)?, tool, args.clone())?;
        assert_eq!(
            reply.pointer("/result/structuredContent/status"),
            Some(&json!("unknown")),
            "tool {tool} ({market}) should fail closed: {reply}"
        );
        assert_eq!(
            reply.pointer("/result/structuredContent/reason"),
            Some(&json!("ls_account_ref_mismatch")),
            "tool {tool} ({market}) reason mismatch: {reply}"
        );
    }
    Ok(())
}

#[test]
fn mcp_ls_account_ref_mismatch_blocks_reads_with_zero_http() -> TestResult {
    const OTHER_ACCT: &str = "99999999999";
    let srv = MockLsServer::start(vec![])?;
    let (rt, clk) = (runtime()?, fixed_clock()?);
    let broker = Broker::read_only(BrokerConfig::new().with_ls(ls_cfg(&srv.origin)))?;
    let mismatched_scope = Scope {
        venue: Venue::Ls,
        account_ref: OTHER_ACCT.to_owned(),
        market: Market::Kr,
        product: Product::Spot,
        mode: Mode::Paper,
        request_id: "req-ls-mismatch".to_owned(),
    };
    assert!(matches!(
        rt.block_on(broker.balances(&mismatched_scope, &clk, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "ls_account_ref_mismatch"
    ));
    assert!(matches!(
        rt.block_on(broker.ls_positions(&mismatched_scope, &clk, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "ls_account_ref_mismatch"
    ));
    assert!(matches!(
        rt.block_on(broker.ls_orders(&mismatched_scope, &LsOrdersQuery::all(), &clk, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "ls_account_ref_mismatch"
    ));

    let mcp = McpServer::new(broker, static_policy(vec![OTHER_ACCT.to_owned()])?);
    assert_mismatch_tools(&rt, &mcp, OTHER_ACCT, "kr", 10)?;
    assert_mismatch_tools(&rt, &mcp, OTHER_ACCT, "us", 20)?;
    let agg = call_tool(
        &rt,
        &mcp,
        99,
        "aggregate_balance",
        json!({"venues": ["ls"], "account_ref": OTHER_ACCT, "market": "kr", "product": "spot", "mode": "paper"}),
    )?;
    assert_eq!(
        agg.pointer("/result/structuredContent/confirmed_venue_count"),
        Some(&json!(0))
    );
    assert_eq!(
        agg.pointer("/result/structuredContent/unconfirmed_venues/0/reason"),
        Some(&json!("ls_account_ref_mismatch"))
    );

    let unbound_cfg = LsConfig::new(&srv.origin, Secret::new("synth-ls-tok".to_owned()))
        .with_allow_overseas(true)
        .with_us_venue(LsUsVenue::Nasdaq)
        .with_order_date("20261127");
    let unbound_mcp = McpServer::new(
        Broker::read_only(BrokerConfig::new().with_ls(unbound_cfg))?,
        static_policy(vec![ACCT_REF.to_owned()])?,
    );
    assert_mismatch_tools(&rt, &unbound_mcp, ACCT_REF, "kr", 200)?;

    let seen = srv.finish()?;
    assert!(seen.is_empty(), "expected 0 HTTP calls, saw {}", seen.len());
    Ok(())
}

fn assert_summary_open_orders<P: McpPolicyPort>(
    rt: &tokio::runtime::Runtime,
    mcp: &McpServer<P>,
    id: u64,
    market: &str,
    expected: &[(&str, &str)],
) -> TestResult {
    let summary = call_tool(
        rt,
        mcp,
        id,
        "get_portfolio_summary",
        json!({"venue":"ls","account_ref":ACCT_REF,"market":market,"product":"spot","mode":"paper"}),
    )?;
    assert_eq!(
        summary.pointer("/result/structuredContent/status"),
        Some(&json!("ok"))
    );
    let items = summary
        .pointer("/result/structuredContent/open_orders/items")
        .and_then(Value::as_array)
        .ok_or("missing open_orders.items")?;
    let actual: Vec<(&str, &str)> = items
        .iter()
        .map(|row| {
            (
                row.get("order_id").and_then(Value::as_str).unwrap_or(""),
                row.get("status").and_then(Value::as_str).unwrap_or(""),
            )
        })
        .collect();
    assert_eq!(
        actual, expected,
        "unexpected {market} open_orders.items: {items:?}"
    );
    Ok(())
}

#[test]
fn mcp_portfolio_summary_filters_terminal_ls_orders_to_open_only() -> TestResult {
    let srv = MockLsServer::start(vec![
        json_ok(cspaq12200_balance(ACCT_REF)),
        us_page_done(t0424_positions_page("", json!([]))),
        us_page_done(t0425_orders_page(
            "",
            json!([
                {"ordno":"8901","orgordno":"0","expcode":"005930","qty":5,"cheqty":0,"ordrem":5,"price":72500,"cfmqty":0},
                {"ordno":"8902","orgordno":"0","expcode":"005930","qty":3,"cheqty":3,"ordrem":0,"price":72400,"cfmqty":0},
                {"ordno":"8903","orgordno":"0","expcode":"005930","qty":4,"cheqty":0,"ordrem":0,"price":72300,"cfmqty":0},
                {"ordno":"8904","orgordno":"8903","expcode":"005930","qty":4,"cheqty":0,"ordrem":0,"price":0,"cfmqty":4},
            ]),
        )),
        us_page_done(cosoq00201_us_balance("00001", json!([]))),
        us_page_done(cosoq00201_us_balance("00001", json!([]))),
        us_page_done(cosaq00102_us_orders(
            "00136",
            json!([
                us_order_row("7701", "0", "02", 5, 0, 5, 0),
                us_order_row("7702", "0", "02", 6, 2, 4, 0),
                us_order_row("7703", "0", "02", 3, 3, 0, 0),
                us_order_row("7704", "0", "02", 4, 0, 0, 0),
                us_order_row("7705", "7704", "08", 4, 0, 0, 4),
            ]),
        )),
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_ls(ls_cfg(&srv.origin)))?;
    let mcp = McpServer::new(broker, static_policy(vec![ACCT_REF.to_owned()])?);
    let rt = runtime()?;

    assert_summary_open_orders(&rt, &mcp, 1, "kr", &[("8901", "open")])?;
    assert_summary_open_orders(&rt, &mcp, 2, "us", &[("7701", "open"), ("7702", "partial")])?;

    let seen = srv.finish()?;
    assert_eq!(seen.len(), 6);
    assert_zero_write_calls(&seen);
    Ok(())
}
