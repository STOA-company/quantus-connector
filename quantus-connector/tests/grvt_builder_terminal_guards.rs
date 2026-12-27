#[path = "common/grvt_terminal_mock.rs"]
mod mock;

use std::time::Duration;

use mock::LoopbackServer;
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Secret,
};
use quantus_connector::{
    summarize_grvt_daily_settlement, GrvtBuilderMarketKind, GrvtBuilderTerminalOptIn,
    GrvtEndpointOverrides, GrvtTerminalMcpServer, GrvtTerminalOrderGate,
};
use serde_json::{json, Value};
use time::OffsetDateTime;

const MAIN: &str = "0x3333333333333333333333333333333333333333";
const BUILDER: &str = "0x2222222222222222222222222222222222222222";
const SIGNER: &str = "0x1111111111111111111111111111111111111111";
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
fn pins_hosts_and_validates_all_roles_before_login() -> Result<(), Box<dyn std::error::Error>> {
    let (rt, clock, deadline) = sample_rt_clock()?;
    let primary = LoopbackServer::start(Vec::new())?;
    let decoy = LoopbackServer::start(Vec::new())?;
    let gated = GrvtTerminalMcpServer::new()
        .with_endpoint_overrides(GrvtEndpointOverrides::single(&primary.origin))
        .with_order_gate(GrvtTerminalOrderGate::with_allow_real_orders(true))
        .with_testnet_api_key(Secret::new("synth-testnet-key".to_owned()));
    for bad_target in [
        "https://trades.grvt.io/full/v1/create_order",
        "https://edge.grvt.io/auth/api_key/login",
        "https://market-data.grvt.io/full/v1/ticker",
        "https://evil.example.com/full/v1/create_order",
        &decoy.origin,
    ] {
        let resp = call_tool(
            &rt,
            &gated,
            &clock,
            deadline,
            101,
            "grvt_testnet_order_submit",
            json!({
                "env": "testnet", "dry_run": false, "target_url": bad_target,
                "instrument": "BTC_USDT_Perp", "sub_account_id": "123456",
                "side": "buy", "size": "0.1"
            }),
        )?;
        assert!(
            resp.get("error").is_some(),
            "expected error for {bad_target}"
        );
    }
    for bad_ov in [
        GrvtEndpointOverrides::new("https://edge.grvt.io", &primary.origin, &primary.origin),
        GrvtEndpointOverrides::new(
            &primary.origin,
            &primary.origin,
            "https://market-data.grvt.io",
        ),
        GrvtEndpointOverrides::new("https://evil.example.com", &primary.origin, &primary.origin),
    ] {
        let bad_srv = GrvtTerminalMcpServer::new()
            .with_endpoint_overrides(bad_ov)
            .with_order_gate(GrvtTerminalOrderGate::with_allow_real_orders(true))
            .with_testnet_api_key(Secret::new("synth-testnet-key".to_owned()));
        let resp = call_tool(
            &rt,
            &bad_srv,
            &clock,
            deadline,
            102,
            "grvt_testnet_order_submit",
            json!({
                "env": "testnet", "dry_run": false,
                "instrument": "BTC_USDT_Perp", "sub_account_id": "123456",
                "side": "buy", "size": "0.1"
            }),
        )?;
        assert!(resp.get("error").is_some());
    }
    assert!(primary.finish()?.is_empty());
    assert!(decoy.finish()?.is_empty());
    Ok(())
}

#[test]
fn enforces_off() -> Result<(), Box<dyn std::error::Error>> {
    let (rt, clock, deadline) = sample_rt_clock()?;
    let trap = LoopbackServer::start(Vec::new())?;
    let off_srv = GrvtTerminalMcpServer::new()
        .with_endpoint_overrides(GrvtEndpointOverrides::single(&trap.origin))
        .with_order_gate(GrvtTerminalOrderGate::with_allow_real_orders(true))
        .with_testnet_api_key(Secret::new("synth-testnet-key".to_owned()));
    for extra_fee in [json!(null), json!(20)] {
        let mut args = json!({
            "env": "testnet", "market_kind": "perp", "main_account_id": MAIN,
            "builder_account_id": BUILDER, "signer": SIGNER,
            "expiration_ns": EXP_NS, "nonce": 1
        });
        if !extra_fee.is_null() {
            if let Some(obj) = args.as_object_mut() {
                obj.insert("fee_tenths_bp".to_owned(), extra_fee);
            }
        }
        let preview = call_tool(
            &rt,
            &off_srv,
            &clock,
            deadline,
            201,
            "grvt_builder_authorize_preview",
            args,
        )?;
        let psc = sc(&preview).ok_or("missing off preview sc")?;
        assert_eq!(psc.get("fee_tenths_bp").and_then(Value::as_u64), Some(0));
        assert_eq!(
            psc.get("opt_in_enabled").and_then(Value::as_bool),
            Some(false)
        );
        assert_eq!(psc.get("payload"), Some(&Value::Null));
    }
    for dry_run in [true, false] {
        let denied = call_tool(
            &rt,
            &off_srv,
            &clock,
            deadline,
            202,
            "grvt_testnet_order_submit",
            json!({
                "env": "testnet", "dry_run": dry_run, "instrument": "BTC_USDT_Perp",
                "sub_account_id": "123456", "side": "buy", "size": "0.1",
                "builder_account_id": BUILDER, "builder_fee_tenths_bp": 20
            }),
        )?;
        assert!(denied.get("error").is_some());
    }
    assert!(trap.finish()?.is_empty());
    Ok(())
}

#[test]
fn enforces_on_constraints() -> Result<(), Box<dyn std::error::Error>> {
    let (rt, clock, deadline) = sample_rt_clock()?;
    let trap = LoopbackServer::start(Vec::new())?;
    let on_srv = GrvtTerminalMcpServer::new()
        .with_endpoint_overrides(GrvtEndpointOverrides::single(&trap.origin))
        .with_order_gate(GrvtTerminalOrderGate::with_allow_real_orders(true))
        .with_builder_opt_in(GrvtBuilderTerminalOptIn::new(
            BUILDER,
            GrvtBuilderMarketKind::Perp,
            20,
        )?)
        .with_testnet_api_key(Secret::new("synth-testnet-key".to_owned()));
    let mismatch_preview = call_tool(
        &rt,
        &on_srv,
        &clock,
        deadline,
        203,
        "grvt_builder_authorize_preview",
        json!({
            "env": "testnet", "market_kind": "perp", "main_account_id": MAIN,
            "builder_account_id": SIGNER, "signer": SIGNER,
            "expiration_ns": EXP_NS, "nonce": 1
        }),
    )?;
    assert!(mismatch_preview.get("error").is_some());
    let over_cfg_preview = call_tool(
        &rt,
        &on_srv,
        &clock,
        deadline,
        204,
        "grvt_builder_authorize_preview",
        json!({
            "env": "testnet", "market_kind": "perp", "main_account_id": MAIN,
            "builder_account_id": BUILDER, "signer": SIGNER, "fee_tenths_bp": 21,
            "expiration_ns": EXP_NS, "nonce": 1
        }),
    )?;
    assert!(over_cfg_preview.get("error").is_some());
    for (acct, fee) in [(SIGNER, 20_u64), (BUILDER, 21_u64)] {
        let bad_order = call_tool(
            &rt,
            &on_srv,
            &clock,
            deadline,
            205,
            "grvt_testnet_order_submit",
            json!({
                "env": "testnet", "dry_run": false, "instrument": "BTC_USDT_Perp",
                "sub_account_id": "123456", "side": "buy", "size": "0.1",
                "builder_account_id": acct, "builder_fee_tenths_bp": fee
            }),
        )?;
        assert!(bad_order.get("error").is_some());
    }
    assert!(trap.finish()?.is_empty());
    Ok(())
}

#[test]
fn rejects_malformed_limit_price_without_market_fallback() -> Result<(), Box<dyn std::error::Error>>
{
    let (rt, clock, deadline) = sample_rt_clock()?;
    let trap = LoopbackServer::start(Vec::new())?;
    let gated = GrvtTerminalMcpServer::new()
        .with_endpoint_overrides(GrvtEndpointOverrides::single(&trap.origin))
        .with_order_gate(GrvtTerminalOrderGate::with_allow_real_orders(true))
        .with_testnet_api_key(Secret::new("synth-testnet-key".to_owned()));
    for bad_px in [
        json!(65000),
        json!(""),
        json!("0"),
        json!("-10"),
        json!("abc"),
        json!(true),
        json!([]),
    ] {
        for dry_run in [true, false] {
            let resp = call_tool(
                &rt,
                &gated,
                &clock,
                deadline,
                301,
                "grvt_testnet_order_submit",
                json!({
                    "env": "testnet", "dry_run": dry_run, "instrument": "BTC_USDT_Perp",
                    "sub_account_id": "123456", "side": "buy", "size": "0.1",
                    "limit_price": bad_px
                }),
            )?;
            assert_eq!(
                resp.get("error")
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_i64),
                Some(-32602),
                "expected InvalidParams for limit_price={bad_px} dry_run={dry_run}"
            );
        }
    }
    assert!(trap.finish()?.is_empty());
    Ok(())
}

#[test]
fn validates_calendar_dates_and_leap_years() -> Result<(), Box<dyn std::error::Error>> {
    for bad_date in ["2026-02-31", "2026-02-29", "2100-02-29", "2026-04-31"] {
        assert!(
            summarize_grvt_daily_settlement(bad_date, GrvtBuilderMarketKind::Perp, &[]).is_err(),
            "expected error for {bad_date}"
        );
    }
    for ok_date in ["2024-02-29", "2000-02-29"] {
        let s = summarize_grvt_daily_settlement(ok_date, GrvtBuilderMarketKind::Perp, &[])?;
        assert_eq!(s.settled_date_utc, ok_date);
    }
    Ok(())
}
