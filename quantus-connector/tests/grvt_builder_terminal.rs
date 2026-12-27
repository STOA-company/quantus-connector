#[path = "common/grvt_terminal_mock.rs"]
mod mock;

use std::time::Duration;

use mock::{LoopbackServer, MockReply};
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Secret,
};
use quantus_connector::{
    grvt_build_terminal_authorize_payload, grvt_terminal_tools,
    grvt_verify_terminal_authorize_payload, summarize_grvt_daily_settlement,
    GrvtBuilderAuthorizeRequest, GrvtBuilderMarketKind, GrvtBuilderTerminalOptIn,
    GrvtEndpointOverrides, GrvtEnv, GrvtFillFeeRecord, GrvtTerminalMcpServer,
    GrvtTerminalOrderGate, GRVT_BUILDER_ENV_ACCOUNT_ID, GRVT_BUILDER_ENV_FEE_TENTHS_BPS,
    GRVT_PERP_MAX_FEE_TENTHS_BP, GRVT_SPOT_MAX_FEE_TENTHS_BP,
};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use time::OffsetDateTime;

const MAIN: &str = "0x3333333333333333333333333333333333333333";
const BUILDER: &str = "0x2222222222222222222222222222222222222222";
const SIGNER: &str = "0x1111111111111111111111111111111111111111";
const ZERO_ADDR: &str = "0x0000000000000000000000000000000000000000";
const SYNTH_SIG: &str = "0x111111111111111111111111111111111111111111111111111111111111111122222222222222222222222222222222222222222222222222222222222222221b";
const EXP_NS: i64 = 1_765_000_000_000_000_000;
const BASE_UNIX_SECS: i64 = 1_763_769_600;

struct FixedClock(UtcInstant);

impl Clock for FixedClock {
    fn now(&self) -> Result<UtcInstant, time::error::ComponentRange> {
        Ok(self.0)
    }
}

fn sample_rt_clock(
) -> Result<(tokio::runtime::Runtime, FixedClock, Deadline), Box<dyn std::error::Error>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?;
    let now = UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(BASE_UNIX_SECS)?)?;
    let deadline = Deadline::after(Duration::from_secs(5)).ok_or("deadline overflow")?;
    Ok((rt, FixedClock(now), deadline))
}

fn call_tool(
    rt: &tokio::runtime::Runtime,
    server: &GrvtTerminalMcpServer,
    clock: &FixedClock,
    deadline: Deadline,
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
    let text = rt
        .block_on(server.handle_jsonrpc_line(&req.to_string(), clock, deadline))
        .ok_or("missing rpc reply")?;
    Ok(serde_json::from_str(&text)?)
}

fn sc(resp: &Value) -> Option<&Value> {
    resp.get("result")?.get("structuredContent")
}

#[test]
fn builder_opt_in_defaults_caps_and_authorize_roundtrip() -> Result<(), Box<dyn std::error::Error>>
{
    assert_eq!(
        (GRVT_PERP_MAX_FEE_TENTHS_BP, GRVT_SPOT_MAX_FEE_TENTHS_BP,),
        (100, 1_000)
    );
    assert_eq!(
        GrvtBuilderTerminalOptIn::from_env_lookup(GrvtBuilderMarketKind::Perp, |_| None)?,
        None
    );
    assert_eq!(
        GrvtBuilderTerminalOptIn::from_env_lookup(GrvtBuilderMarketKind::Spot, |_| Some(
            " ".to_owned()
        ))?,
        None
    );
    assert!(
        GrvtBuilderTerminalOptIn::from_env_lookup(GrvtBuilderMarketKind::Perp, |k| {
            (k == GRVT_BUILDER_ENV_ACCOUNT_ID).then(|| BUILDER.to_owned())
        })
        .is_err()
    );
    assert!(
        GrvtBuilderTerminalOptIn::from_env_lookup(GrvtBuilderMarketKind::Perp, |k| match k {
            GRVT_BUILDER_ENV_ACCOUNT_ID => Some(ZERO_ADDR.to_owned()),
            GRVT_BUILDER_ENV_FEE_TENTHS_BPS => Some("20".to_owned()),
            _ => None,
        })
        .is_err()
    );
    assert!(GrvtBuilderTerminalOptIn::new(BUILDER, GrvtBuilderMarketKind::Perp, 0).is_err());
    assert!(GrvtBuilderTerminalOptIn::new(BUILDER, GrvtBuilderMarketKind::Perp, 101).is_err());
    assert!(GrvtBuilderTerminalOptIn::new(BUILDER, GrvtBuilderMarketKind::Spot, 1_001).is_err());

    let perp_opt = GrvtBuilderTerminalOptIn::new(BUILDER, GrvtBuilderMarketKind::Perp, 20)?;
    let req = GrvtBuilderAuthorizeRequest {
        env: GrvtEnv::Testnet,
        main_account_id: "0x333333333333333333333333333333333333333A",
        signer: SIGNER,
        signature_hex: SYNTH_SIG,
        expiration_ns: EXP_NS,
        nonce: 7,
    };
    let payload = grvt_build_terminal_authorize_payload(&perp_opt, &req)?;
    let verified = grvt_verify_terminal_authorize_payload(
        &payload,
        GrvtEnv::Testnet,
        GrvtBuilderMarketKind::Perp,
    )?;
    assert_eq!(
        (verified.chain_id, verified.active_fee_tenths_bp),
        (326, 20)
    );
    assert!(grvt_verify_terminal_authorize_payload(
        &payload,
        GrvtEnv::Prod,
        GrvtBuilderMarketKind::Perp
    )
    .is_err());

    let spot_opt = GrvtBuilderTerminalOptIn::new(BUILDER, GrvtBuilderMarketKind::Spot, 50)?;
    let spot_req = GrvtBuilderAuthorizeRequest {
        env: GrvtEnv::Prod,
        main_account_id: MAIN,
        ..req
    };
    let spot_payload = grvt_build_terminal_authorize_payload(&spot_opt, &spot_req)?;
    let spot_v = grvt_verify_terminal_authorize_payload(
        &spot_payload,
        GrvtEnv::Prod,
        GrvtBuilderMarketKind::Spot,
    )?;
    assert_eq!(
        (spot_v.chain_id, spot_v.max_spot_fee_rate.as_str()),
        (325, "0.05")
    );
    Ok(())
}

#[test]
fn daily_settlement_detects_duplicates_and_cap_breach() -> Result<(), Box<dyn std::error::Error>> {
    let mk = |id: &str, inst: &str, n: u32, f: u32, bf: u32| GrvtFillFeeRecord {
        trade_id: id.to_owned(),
        instrument: inst.to_owned(),
        notional_usd: Decimal::from(n),
        fee_paid_usd: Decimal::from(f),
        builder_fee_usd: Decimal::from(bf),
        settled_date_utc: "2026-12-20".to_owned(),
    };
    let rows = vec![
        mk("t-1", "BTC_USDT_Perp", 10_000, 5, 2),
        mk("t-1", "BTC_USDT_Perp", 10_000, 5, 2),
        mk("t-2", "ETH_USDT_Perp", 1_000, 3, 2),
    ];
    let s = summarize_grvt_daily_settlement("2026-12-20", GrvtBuilderMarketKind::Perp, &rows)?;
    assert_eq!((s.fill_count, s.unique_trade_count), (3, 2));
    assert_eq!(s.duplicate_trade_ids, vec!["t-1"]);
    assert_eq!(s.cap_exceeded_trade_ids, vec!["t-2"]);
    assert_eq!(
        (s.total_notional_usd, s.total_builder_fee_usd),
        (Decimal::from(11_000_u32), Decimal::from(4_u32))
    );
    assert!(s.has_alerts());
    Ok(())
}

#[test]
fn mcp_funding_oi_read_loopback() -> Result<(), Box<dyn std::error::Error>> {
    let tools = grvt_terminal_tools();
    assert_eq!(tools.len(), 3);
    assert!(tools
        .first()
        .is_some_and(|t| t.annotations.read_only_hint && !t.annotations.destructive_hint));
    assert!(tools
        .get(1)
        .is_some_and(|t| t.annotations.read_only_hint && !t.annotations.destructive_hint));
    assert!(tools
        .get(2)
        .is_some_and(|t| !t.annotations.read_only_hint && t.annotations.destructive_hint));

    let (rt, clock, deadline) = sample_rt_clock()?;
    let mock_read = LoopbackServer::start(vec![MockReply {
        status: 200,
        headers: Vec::new(),
        body: json!({ "result": {
            "instrument": "BTC_USDT_Perp",
            "funding_rate": "-0.00015",
            "open_interest": "1234.56",
            "mark_price": "95000.25",
            "index_price": "94999.75",
            "event_time": (i128::from(BASE_UNIX_SECS) * 1_000_000_000).to_string()
        }})
        .to_string(),
    }])?;
    let server = GrvtTerminalMcpServer::new()
        .with_endpoint_overrides(GrvtEndpointOverrides::single(&mock_read.origin));
    let funding = call_tool(
        &rt,
        &server,
        &clock,
        deadline,
        1,
        "grvt_funding_oi_read",
        json!({ "instrument": "BTC/USDT:USDT" }),
    )?;
    let fsc = sc(&funding).ok_or("missing funding sc")?;
    assert_eq!(
        fsc.get("funding_rate").and_then(Value::as_str),
        Some("-0.00015")
    );
    assert_eq!(
        fsc.get("open_interest").and_then(Value::as_str),
        Some("1234.56")
    );
    assert_eq!(mock_read.finish()?, vec!["/full/v1/ticker"]);
    Ok(())
}

#[test]
fn mcp_builder_authorize_preview_and_cap() -> Result<(), Box<dyn std::error::Error>> {
    let (rt, clock, deadline) = sample_rt_clock()?;
    let opt_in = GrvtBuilderTerminalOptIn::new(BUILDER, GrvtBuilderMarketKind::Perp, 20)?;
    let server = GrvtTerminalMcpServer::new().with_builder_opt_in(opt_in);
    let preview = call_tool(
        &rt,
        &server,
        &clock,
        deadline,
        2,
        "grvt_builder_authorize_preview",
        json!({
            "env": "testnet", "market_kind": "perp", "main_account_id": MAIN,
            "builder_account_id": BUILDER, "signer": SIGNER, "fee_tenths_bp": 20,
            "expiration_ns": EXP_NS, "nonce": 1,
            "fills": [{
                "trade_id": "t-10", "instrument": "BTC_USDT_Perp", "notional_usd": "10000",
                "fee_paid_usd": "5", "builder_fee_usd": "2", "settled_date_utc": "2026-12-20"
            }]
        }),
    )?;
    let psc = sc(&preview).ok_or("missing preview sc")?;
    assert_eq!(psc.get("chain_id").and_then(Value::as_u64), Some(326));
    assert_eq!(
        psc.get("opt_in_enabled").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(psc.get("http_calls").and_then(Value::as_u64), Some(0));
    assert_eq!(
        psc.get("daily_settlement")
            .and_then(|v| v.get("effective_builder_bps"))
            .and_then(Value::as_str),
        Some("2")
    );
    let bad_cap = call_tool(
        &rt,
        &server,
        &clock,
        deadline,
        3,
        "grvt_builder_authorize_preview",
        json!({
            "env": "testnet", "market_kind": "perp", "main_account_id": MAIN,
            "builder_account_id": BUILDER, "signer": SIGNER, "fee_tenths_bp": 101,
            "expiration_ns": EXP_NS, "nonce": 1
        }),
    )?;
    assert!(bad_cap.get("error").is_some());
    Ok(())
}

#[test]
fn mcp_order_submit_hard_blocks_prod_and_ungated() -> Result<(), Box<dyn std::error::Error>> {
    assert!(!GrvtTerminalOrderGate::default().allow_real_orders());
    assert!(
        !GrvtTerminalOrderGate::from_env_lookup(|_| Some("true".to_owned())).allow_real_orders()
    );
    assert!(GrvtTerminalOrderGate::from_env_lookup(|_| Some("1".to_owned())).allow_real_orders());
    let (rt, clock, deadline) = sample_rt_clock()?;

    let trap = LoopbackServer::start(Vec::new())?;
    let closed = GrvtTerminalMcpServer::new()
        .with_endpoint_overrides(GrvtEndpointOverrides::single(&trap.origin));
    let dry = call_tool(
        &rt,
        &closed,
        &clock,
        deadline,
        4,
        "grvt_testnet_order_submit",
        json!({
            "instrument": "BTC_USDT_Perp", "sub_account_id": "123456",
            "side": "buy", "size": "0.1"
        }),
    )?;
    assert_eq!(
        sc(&dry)
            .and_then(|v| v.get("dry_run"))
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        sc(&dry)
            .and_then(|v| v.get("http_calls"))
            .and_then(Value::as_u64),
        Some(0)
    );
    for bad_req in [
        json!({ "env": "prod", "dry_run": true, "instrument": "BTC_USDT_Perp", "sub_account_id": "123456", "side": "buy", "size": "0.1" }),
        json!({ "env": "mainnet", "dry_run": true, "instrument": "BTC_USDT_Perp", "sub_account_id": "123456", "side": "buy", "size": "0.1" }),
        json!({ "env": "testnet", "dry_run": true, "target_url": "https://trades.grvt.io/full/v1/create_order", "instrument": "BTC_USDT_Perp", "sub_account_id": "123456", "side": "buy", "size": "0.1" }),
        json!({ "env": "testnet", "dry_run": false, "instrument": "BTC_USDT_Perp", "sub_account_id": "123456", "side": "buy", "size": "0.1" }),
    ] {
        let blocked = call_tool(
            &rt,
            &closed,
            &clock,
            deadline,
            5,
            "grvt_testnet_order_submit",
            bad_req,
        )?;
        assert!(blocked.get("error").is_some());
    }
    assert!(trap.finish()?.is_empty());
    Ok(())
}

#[test]
fn mcp_order_submit_allows_gated_loopback_testnet() -> Result<(), Box<dyn std::error::Error>> {
    let (rt, clock, deadline) = sample_rt_clock()?;
    let mock_order = LoopbackServer::start(vec![
        MockReply {
            status: 200,
            headers: vec![
                (
                    "Set-Cookie".to_owned(),
                    "gravity=synth-cookie; Path=/; HttpOnly".to_owned(),
                ),
                ("X-Grvt-Account-Id".to_owned(), MAIN.to_owned()),
            ],
            body: "{\"status\":\"ok\"}".to_owned(),
        },
        MockReply {
            status: 200,
            headers: Vec::new(),
            body: json!({ "result": { "order_id": "ord-loopback-1", "status": "OPEN" } })
                .to_string(),
        },
    ])?;
    let gated = GrvtTerminalMcpServer::new()
        .with_endpoint_overrides(GrvtEndpointOverrides::single(&mock_order.origin))
        .with_order_gate(GrvtTerminalOrderGate::from_env_lookup(|_| {
            Some("1".to_owned())
        }))
        .with_builder_opt_in(GrvtBuilderTerminalOptIn::new(
            BUILDER,
            GrvtBuilderMarketKind::Perp,
            20,
        )?)
        .with_testnet_api_key(Secret::new("synth-testnet-key".to_owned()));
    let prod_blocked = call_tool(
        &rt,
        &gated,
        &clock,
        deadline,
        6,
        "grvt_testnet_order_submit",
        json!({ "env": "prod", "dry_run": false, "instrument": "BTC_USDT_Perp", "sub_account_id": "123456", "side": "buy", "size": "0.1" }),
    )?;
    assert!(prod_blocked.get("error").is_some());
    let ok = call_tool(
        &rt,
        &gated,
        &clock,
        deadline,
        7,
        "grvt_testnet_order_submit",
        json!({
            "env": "testnet", "dry_run": false, "instrument": "BTC_USDT_Perp",
            "sub_account_id": "123456", "side": "buy", "size": "0.1",
            "limit_price": "90000", "builder_account_id": BUILDER, "builder_fee_tenths_bp": 20
        }),
    )?;
    assert_eq!(
        sc(&ok)
            .and_then(|v| v.get("submitted"))
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        mock_order.finish()?,
        vec!["/auth/api_key/login", "/full/v1/create_order"]
    );
    Ok(())
}
