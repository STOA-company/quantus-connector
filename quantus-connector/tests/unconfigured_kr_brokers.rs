//! Unconfigured KR brokers (`Nh`, `Ls`, `Kb`, `Meritz`) fail closed with zero HTTP.
use std::time::Duration;

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency,
};
use quantus_connector::{
    AssetClass, Broker, BrokerConfig, ConnectorError, Instrument, Market, McpPolicySnapshot,
    McpServer, Mode, Product, Scope, StaticMcpPolicy, Venue,
};
use serde_json::{json, Value};
use time::OffsetDateTime;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const FIXED_UNIX_SECS: i64 = 1_763_769_600;
const ALLOWED_ACCT: &str = "acct-demo-01";
const KR_BROKER_CASES: [(Venue, &str, &str); 4] = [
    (Venue::Nh, "nh", "nh_not_configured"),
    (Venue::Ls, "ls", "ls_not_configured"),
    (Venue::Kb, "kb", "kb_not_configured"),
    (Venue::Meritz, "meritz", "meritz_not_configured"),
];

fn clock() -> Result<FixedClock, Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(FIXED_UNIX_SECS)?;
    Ok(FixedClock(UtcInstant::from_offset(dt)?))
}

fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(2)).ok_or("deadline overflow")
}

fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

fn kr_scope(venue: Venue, req_id: &str) -> Scope {
    Scope {
        venue,
        account_ref: ALLOWED_ACCT.to_owned(),
        market: Market::Kr,
        product: Product::Spot,
        mode: Mode::Demo,
        request_id: req_id.to_owned(),
    }
}

fn kr_instrument() -> Result<Instrument, Box<dyn std::error::Error>> {
    Ok(Instrument {
        asset_class: AssetClass::Equity,
        product: Product::Spot,
        market: Market::Kr,
        symbol: "005930".to_owned(),
        exchange: "KRX".to_owned(),
        currency: Currency::new("KRW")?,
    })
}

fn ptr<'a>(value: &'a Value, path: &str) -> Result<&'a Value, String> {
    value
        .pointer(path)
        .ok_or_else(|| format!("missing json pointer {path} in {value}"))
}

#[test]
fn unconfigured_quote_and_balances_fail_closed_with_zero_http() -> TestResult {
    let rt = runtime()?;
    let clk = clock()?;
    let dl = deadline()?;
    let broker = Broker::read_only(BrokerConfig::new())?;
    let instrument = kr_instrument()?;

    for (venue, wire, expected_reason) in KR_BROKER_CASES {
        let scope = kr_scope(venue, wire);
        let quote_err = rt.block_on(broker.quote(&scope, &instrument, &clk, dl));
        assert_eq!(
            quote_err,
            Err(ConnectorError::Unsupported {
                reason: expected_reason.to_owned(),
            })
        );
        let bal_err = rt.block_on(broker.balances(&scope, &clk, dl));
        assert_eq!(
            bal_err,
            Err(ConnectorError::Unsupported {
                reason: expected_reason.to_owned(),
            })
        );
    }
    Ok(())
}

fn send_mcp_tool(
    rt: &tokio::runtime::Runtime,
    server: &McpServer<StaticMcpPolicy>,
    clk: &FixedClock,
    id: usize,
    name: &str,
    args: Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    let req = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": name, "arguments": args }
    })
    .to_string();
    let reply = rt
        .block_on(server.handle_jsonrpc_line(&req, clk, deadline()?))
        .ok_or("missing mcp reply")?;
    Ok(serde_json::from_str(&reply)?)
}

fn assert_mcp_venue_refused(
    rt: &tokio::runtime::Runtime,
    server: &McpServer<StaticMcpPolicy>,
    clk: &FixedClock,
    base_id: usize,
    wire: &str,
    expected_reason: &str,
) -> TestResult {
    let caps = send_mcp_tool(
        rt,
        server,
        clk,
        base_id,
        "get_capabilities",
        json!({ "venue": wire }),
    )?;
    assert_eq!(ptr(&caps, "/result/isError")?, false);
    let cap_v = ptr(&caps, "/result/structuredContent/venues/0")?;
    assert_eq!(ptr(cap_v, "/venue")?, wire);
    assert_eq!(ptr(cap_v, "/configured")?, false);
    assert_eq!(ptr(cap_v, "/not_configured_reason")?, "not_configured");

    let base = json!({ "venue": wire, "account_ref": ALLOWED_ACCT });
    let with_sym = json!({ "venue": wire, "symbol": "005930", "account_ref": ALLOWED_ACCT });
    let calls = [
        (1, "get_quote", with_sym.clone()),
        (2, "get_balance", base.clone()),
        (3, "get_positions", base.clone()),
        (4, "list_orders", base.clone()),
        (5, "get_executions", base.clone()),
        (6, "get_rules", base.clone()),
        (7, "get_portfolio_summary", base),
    ];
    for (offset, tool, args) in calls {
        let resp = send_mcp_tool(rt, server, clk, base_id + offset, tool, args)?;
        assert_eq!(ptr(&resp, "/result/isError")?, true);
        assert_eq!(
            ptr(&resp, "/result/structuredContent/status")?,
            "unsupported"
        );
        assert_eq!(
            ptr(&resp, "/result/structuredContent/reason")?,
            expected_reason
        );
    }

    let book = send_mcp_tool(rt, server, clk, base_id + 8, "get_order_book", with_sym)?;
    assert_eq!(ptr(&book, "/result/isError")?, true);
    assert_eq!(
        ptr(&book, "/result/structuredContent/status")?,
        "unsupported"
    );
    Ok(())
}

#[test]
fn mcp_tools_parse_and_refuse_unconfigured_with_zero_http() -> TestResult {
    let rt = runtime()?;
    let clk = clock()?;
    let broker = Broker::read_only(BrokerConfig::new())?;
    let expiry = OffsetDateTime::from_unix_timestamp(FIXED_UNIX_SECS + 3600)?;
    let policy = McpPolicySnapshot {
        allowed_venues: vec![Venue::Nh, Venue::Ls, Venue::Kb, Venue::Meritz],
        allowed_account_refs: vec![ALLOWED_ACCT.to_owned()],
        revoked: false,
        expires_at: Some(UtcInstant::from_offset(expiry)?),
        policy_generation: 1,
    };
    let server = McpServer::new(broker, StaticMcpPolicy::new(policy));

    let all_caps = send_mcp_tool(&rt, &server, &clk, 1, "get_capabilities", json!({}))?;
    assert_eq!(
        ptr(&all_caps, "/result/structuredContent/venues")?
            .as_array()
            .map(Vec::len),
        Some(8)
    );

    for (idx, (_, wire, expected_reason)) in KR_BROKER_CASES.iter().enumerate() {
        assert_mcp_venue_refused(&rt, &server, &clk, 100 + idx * 10, wire, expected_reason)?;
    }
    Ok(())
}
