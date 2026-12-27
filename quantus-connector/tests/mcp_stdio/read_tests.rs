use quantus_connector::{Broker, BrokerConfig, McpServer, StaticMcpPolicy};
use serde_json::{json, Value};

use crate::server::{
    all_venues_policy, binance_cfg, bybit_cfg, dbfi_cfg, fixed_clock, json_ok, okx_cfg, ptr,
    runtime, send_rpc, toss_cfg, MockLoopbackServer, MockReply, TestResult, ALLOWED_ACCT,
};

fn tool_call_req(id: u64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    })
}

#[test]
fn dbfi_quote_success_disconnect_unknown_and_unsupported_product_are_distinct() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let dbfi_srv = MockLoopbackServer::start(vec![
        json_ok(r#"{"rsp_cd":"00000","rsp_msg":"OK","Out":{"Prpr":"72000"}}"#),
        MockReply::DropTcp,
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_dbfi(dbfi_cfg(&dbfi_srv.origin)))?;
    let server = McpServer::new(broker, StaticMcpPolicy::new(all_venues_policy()?));

    let ok_resp = send_rpc(
        &rt,
        &server,
        &clock,
        &tool_call_req(
            1,
            "get_quote",
            json!({
                "venue": "dbfi", "symbol": "005930", "market": "kr",
                "product": "stock", "account_ref": ALLOWED_ACCT, "mode": "demo"
            }),
        ),
    )?;
    assert_eq!(ptr(&ok_resp, "/result/isError")?, false);
    assert_eq!(ptr(&ok_resp, "/result/structuredContent/status")?, "ok");
    assert_eq!(ptr(&ok_resp, "/result/structuredContent/venue")?, "dbfi");
    assert_eq!(ptr(&ok_resp, "/result/structuredContent/price")?, "72000");
    assert_eq!(ptr(&ok_resp, "/result/structuredContent/currency")?, "KRW");
    assert!(ptr(&ok_resp, "/result/structuredContent/observed_at")?.is_string());

    let drop_resp = send_rpc(
        &rt,
        &server,
        &clock,
        &tool_call_req(
            2,
            "get_quote",
            json!({ "venue": "dbfi", "symbol": "005930", "account_ref": ALLOWED_ACCT }),
        ),
    )?;
    assert_eq!(ptr(&drop_resp, "/result/isError")?, true);
    assert_eq!(
        ptr(&drop_resp, "/result/structuredContent/status")?,
        "unknown"
    );
    assert_eq!(
        ptr(&drop_resp, "/result/structuredContent/error_kind")?,
        "unknown"
    );
    assert!(drop_resp
        .pointer("/result/structuredContent/price")
        .is_none());

    let unsup_resp = send_rpc(
        &rt,
        &server,
        &clock,
        &tool_call_req(
            3,
            "get_quote",
            json!({
                "venue": "dbfi", "symbol": "005930", "product": "future", "account_ref": ALLOWED_ACCT
            }),
        ),
    )?;
    assert_eq!(ptr(&unsup_resp, "/result/isError")?, true);
    assert_eq!(
        ptr(&unsup_resp, "/result/structuredContent/status")?,
        "unsupported"
    );
    assert_eq!(
        ptr(&unsup_resp, "/result/structuredContent/reason")?,
        "unsupported_product"
    );

    let reqs = dbfi_srv.finish()?;
    assert_eq!(
        reqs.len(),
        2,
        "unsupported product must trigger 0 HTTP calls"
    );
    assert_eq!(reqs.first().map(|r| r.method.as_str()), Some("POST"));
    Ok(())
}

#[test]
fn binance_balance_via_mcp_preserves_decimal_and_semantics() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let binance_srv = MockLoopbackServer::start(vec![json_ok(
        r#"{"balances":[{"asset":"USDT","free":"1000.25","locked":"12.50"},{"asset":"BTC","free":"0","locked":"0"}]}"#,
    )])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_binance(binance_cfg(&binance_srv.origin)))?;
    let server = McpServer::new(broker, StaticMcpPolicy::new(all_venues_policy()?));

    let resp = send_rpc(
        &rt,
        &server,
        &clock,
        &tool_call_req(
            4,
            "get_balance",
            json!({
                "venue": "binance", "market": "global", "product": "spot",
                "account_ref": ALLOWED_ACCT, "mode": "paper"
            }),
        ),
    )?;
    assert_eq!(ptr(&resp, "/result/isError")?, false);
    let body = ptr(&resp, "/result/structuredContent")?;
    assert_eq!(ptr(body, "/venue")?, "binance");
    assert_eq!(ptr(body, "/mode")?, "paper");
    assert_eq!(
        ptr(body, "/semantics")?,
        "exchange_free_not_settlement_guaranteed"
    );
    assert_eq!(ptr(body, "/entries/0/currency")?, "USDT");
    assert_eq!(ptr(body, "/entries/0/free")?, "1000.25");
    assert_eq!(ptr(body, "/entries/0/locked")?, "12.50");

    let reqs = binance_srv.finish()?;
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs.first().map(|r| r.method.as_str()), Some("GET"));
    assert_eq!(
        reqs.first().map(|r| r.path.as_str()),
        Some("/api/v3/account")
    );
    assert!(reqs
        .first()
        .is_some_and(|r| r.raw_query.contains("signature=")));
    Ok(())
}

#[test]
fn compare_prices_computes_same_currency_spread_and_flags_errors_without_zero_masking() -> TestResult
{
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let dbfi_srv = MockLoopbackServer::start(vec![json_ok(
        r#"{"rsp_cd":"00000","rsp_msg":"OK","Out":{"Prpr":"72000"}}"#,
    )])?;
    let toss_srv = MockLoopbackServer::start(vec![
        json_ok(r#"{"result":[{"symbol":"005930","lastPrice":"71500"}]}"#),
        json_ok(r#"{"result":{"bids":[{"price":"71400"}],"asks":[{"price":"71600"}]}}"#),
    ])?;
    let bybit_srv = MockLoopbackServer::start(vec![MockReply::DropTcp])?;
    let okx_srv = MockLoopbackServer::start(Vec::new())?;

    let broker = Broker::read_only(
        BrokerConfig::new()
            .with_dbfi(dbfi_cfg(&dbfi_srv.origin))
            .with_toss(toss_cfg(&toss_srv.origin, false))
            .with_bybit(bybit_cfg(&bybit_srv.origin))
            .with_okx(okx_cfg(&okx_srv.origin)),
    )?;
    let server = McpServer::new(broker, StaticMcpPolicy::new(all_venues_policy()?));

    let resp = send_rpc(
        &rt,
        &server,
        &clock,
        &tool_call_req(
            5,
            "compare_prices",
            json!({
                "account_ref": ALLOWED_ACCT,
                "targets": [
                    { "venue": "dbfi", "symbol": "005930", "market": "kr", "product": "stock" },
                    { "venue": "toss", "symbol": "005930", "market": "kr", "product": "stock" },
                    { "venue": "bybit", "symbol": "BTC/USDT", "market": "global", "product": "spot" },
                    { "venue": "okx", "symbol": "BTC/USDT", "market": "global", "product": "spot" }
                ]
            }),
        ),
    )?;
    assert_eq!(ptr(&resp, "/result/isError")?, false);
    assert_compare_prices_body(ptr(&resp, "/result/structuredContent")?)?;

    assert_eq!(dbfi_srv.finish()?.len(), 1);
    assert_eq!(toss_srv.finish()?.len(), 2);
    assert_eq!(bybit_srv.finish()?.len(), 1);
    assert!(okx_srv.finish()?.is_empty());
    Ok(())
}

fn assert_compare_prices_body(body: &Value) -> TestResult {
    assert_eq!(ptr(body, "/status")?, "partial");
    assert_eq!(ptr(body, "/quoted_count")?, 2);
    assert_eq!(ptr(body, "/unknown_count")?, 1);
    assert_eq!(ptr(body, "/unsupported_count")?, 1);
    assert_eq!(ptr(body, "/comparisons_by_currency/0/currency")?, "KRW");
    assert_eq!(ptr(body, "/comparisons_by_currency/0/min_venue")?, "toss");
    assert_eq!(ptr(body, "/comparisons_by_currency/0/min_price")?, "71500");
    assert_eq!(ptr(body, "/comparisons_by_currency/0/max_venue")?, "dbfi");
    assert_eq!(ptr(body, "/comparisons_by_currency/0/max_price")?, "72000");
    assert_eq!(ptr(body, "/comparisons_by_currency/0/spread")?, "500");

    let rows = ptr(body, "/results")?.as_array().ok_or("results missing")?;
    let bybit = rows
        .iter()
        .find(|r| r.get("venue").and_then(Value::as_str) == Some("bybit"))
        .ok_or("bybit row missing")?;
    assert_eq!(ptr(bybit, "/status")?, "unknown");
    assert!(bybit.get("price").is_none());

    let okx = rows
        .iter()
        .find(|r| r.get("venue").and_then(Value::as_str) == Some("okx"))
        .ok_or("okx row missing")?;
    assert_eq!(ptr(okx, "/status")?, "unsupported");
    assert_eq!(ptr(okx, "/reason")?, "okx_quote_not_supported");
    assert!(okx.get("price").is_none());
    Ok(())
}

#[test]
fn aggregate_balance_separates_currency_venue_and_semantics_and_lists_unconfirmed() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let binance_srv = MockLoopbackServer::start(vec![json_ok(
        r#"{"balances":[{"asset":"USDT","free":"1000.25","locked":"10.00"}]}"#,
    )])?;
    let okx_srv = MockLoopbackServer::start(vec![json_ok(
        r#"{"code":"0","msg":"","data":[{"details":[{"ccy":"USDT","availBal":"500.50","frozenBal":"25.00","cashBal":"525.50","eq":"525.50"}]}]}"#,
    )])?;
    let toss_srv = MockLoopbackServer::start(vec![
        json_ok(r#"{"result":{"marketValue":{"amount":{"krw":"140000","usd":"0"}},"items":[]}}"#),
        json_ok(r#"{"result":{"currency":"KRW","cashBuyingPower":"100000"}}"#),
    ])?;
    let bybit_srv = MockLoopbackServer::start(vec![MockReply::DropTcp])?;

    let broker = Broker::read_only(
        BrokerConfig::new()
            .with_binance(binance_cfg(&binance_srv.origin))
            .with_okx(okx_cfg(&okx_srv.origin))
            .with_toss(toss_cfg(&toss_srv.origin, false))
            .with_bybit(bybit_cfg(&bybit_srv.origin)),
    )?;
    let server = McpServer::new(broker, StaticMcpPolicy::new(all_venues_policy()?));

    let resp = send_rpc(
        &rt,
        &server,
        &clock,
        &tool_call_req(
            6,
            "aggregate_balance",
            json!({
                "account_ref": ALLOWED_ACCT,
                "venues": ["binance", "okx", "toss", "bybit"]
            }),
        ),
    )?;
    assert_eq!(ptr(&resp, "/result/isError")?, false);
    assert_aggregate_balance_body(ptr(&resp, "/result/structuredContent")?)?;

    assert_eq!(binance_srv.finish()?.len(), 1);
    assert_eq!(okx_srv.finish()?.len(), 1);
    assert_eq!(toss_srv.finish()?.len(), 2);
    assert_eq!(bybit_srv.finish()?.len(), 1);
    Ok(())
}

fn assert_aggregate_balance_body(body: &Value) -> TestResult {
    assert_eq!(ptr(body, "/status")?, "partial");
    assert_eq!(ptr(body, "/cross_currency_summed")?, false);
    assert_eq!(ptr(body, "/confirmed_venue_count")?, 3);
    assert_eq!(ptr(body, "/unconfirmed_venue_count")?, 1);
    assert_eq!(ptr(body, "/buckets")?.as_array().map(Vec::len), Some(3));

    let totals = ptr(body, "/by_currency_and_semantics")?
        .as_array()
        .ok_or("totals array missing")?;
    assert_eq!(totals.len(), 3);
    let find_total = |ccy: &str, sem: &str| -> Result<&Value, &'static str> {
        totals
            .iter()
            .find(|row| {
                row.get("currency").and_then(Value::as_str) == Some(ccy)
                    && row.get("semantics").and_then(Value::as_str) == Some(sem)
            })
            .ok_or("missing currency/semantics bucket")
    };
    let usdt_binance = find_total("USDT", "exchange_free_not_settlement_guaranteed")?;
    assert_eq!(ptr(usdt_binance, "/free")?, "1000.25");
    assert_eq!(ptr(usdt_binance, "/total")?, "1010.25");
    assert_eq!(ptr(usdt_binance, "/incomplete")?, true);

    let usdt_okx = find_total("USDT", "settlement_verified")?;
    assert_eq!(ptr(usdt_okx, "/free")?, "500.50");
    assert_eq!(ptr(usdt_okx, "/total")?, "525.50");

    let krw_toss = find_total("KRW", "exchange_free_not_settlement_guaranteed")?;
    assert_eq!(ptr(krw_toss, "/free")?, "100000");

    assert_eq!(ptr(body, "/unconfirmed_venues/0/venue")?, "bybit");
    assert_eq!(ptr(body, "/unconfirmed_venues/0/status")?, "unknown");
    Ok(())
}

#[test]
fn binance_quote_and_capabilities_reflect_spot_support_and_missing_linear() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let ticker = r#"{"symbol":"BTCUSDT","lastPrice":"91234.50","bidPrice":"91234.00","askPrice":"91235.00","closeTime":1763769600000}"#;
    let binance_srv = MockLoopbackServer::start(vec![json_ok(ticker), json_ok(ticker)])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_binance(binance_cfg(&binance_srv.origin)))?;
    let server = McpServer::new(broker, StaticMcpPolicy::new(all_venues_policy()?));
    let call = |id, name, args| send_rpc(&rt, &server, &clock, &tool_call_req(id, name, args));

    let caps = call(7, "get_capabilities", json!({ "venue": "binance" }))?;
    let venue = ptr(&caps, "/result/structuredContent/venues/0")?;
    assert!(!venue.to_string().contains("binance_quote_not_supported"));
    assert_eq!(
        ptr(venue, "/capabilities/0/supported_operations")?,
        &json!(["get_quote", "get_balance"])
    );
    let lin_unsup = ptr(venue, "/capabilities/1/unsupported_operations")?.to_string();
    assert!(lin_unsup.contains("binance_linear_not_configured"));

    let spot_args = json!({
        "venue": "binance", "symbol": "BTC/USDT", "market": "global",
        "product": "spot", "account_ref": ALLOWED_ACCT
    });
    let spot_q = call(8, "get_quote", spot_args)?;
    assert_eq!(ptr(&spot_q, "/result/isError")?, false);
    assert_eq!(ptr(&spot_q, "/result/structuredContent/price")?, "91234.5");
    assert_eq!(ptr(&spot_q, "/result/structuredContent/currency")?, "USDT");

    let lin_args = json!({
        "venue": "binance", "symbol": "BTC/USDT:USDT", "market": "global",
        "product": "linear_perp", "account_ref": ALLOWED_ACCT
    });
    let lin_q = call(9, "get_quote", lin_args)?;
    let lin_body = ptr(&lin_q, "/result/structuredContent")?;
    assert_eq!(ptr(&lin_q, "/result/isError")?, true);
    assert_eq!(ptr(lin_body, "/reason")?, "binance_linear_not_configured");

    let cmp_args = json!({ "symbol": "BTC/USDT", "account_ref": ALLOWED_ACCT });
    let cmp = call(10, "compare_prices", cmp_args)?;
    let cmp_body = ptr(&cmp, "/result/structuredContent")?;
    assert_eq!(ptr(cmp_body, "/quoted_count")?, 1);
    assert_eq!(ptr(cmp_body, "/results/0/venue")?, "binance");

    let reqs = binance_srv.finish()?;
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs.first().map(|r| r.path.as_str()),
        Some("/api/v3/ticker/24hr")
    );
    Ok(())
}
