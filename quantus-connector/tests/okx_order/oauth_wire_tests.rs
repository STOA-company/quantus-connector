use qb_types::Secret;
use quantus_connector::{
    Mode, OkxAuthProfile, OkxBrokerCode, OkxCancelOrderRequest, OkxConfig, OkxOAuthCredentials,
    OkxOrderClient, OkxOrderDispatchOutcome, OkxOrderSubmitOutcome, OkxOrderType, OkxWriteGuard,
    OrderSide, Product,
};
use serde_json::Value;

use crate::{
    ledger::{
        okx_batch_approval, okx_cancel_approval, okx_intent, okx_order_approval, okx_policy,
        InMemoryOrderLedger,
    },
    server::{CapturedHttp, MockOkxOrderServer, ServerReply},
    wire_tests::{deadline, dec, fixed_clock, okx_scope, runtime, single_ack, swap_order},
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const OAUTH_TOKEN: &str = "synth-oauth-order-token";
const OAUTH_BEARER: &str = "Bearer synth-oauth-order-token";

fn oauth_client(origin: &str) -> Result<OkxOrderClient, Box<dyn std::error::Error>> {
    let cfg = OkxConfig::new(
        origin,
        OkxAuthProfile::OAuth(OkxOAuthCredentials::new(Secret::new(
            OAUTH_TOKEN.to_owned(),
        ))),
    )
    .with_broker_code(OkxBrokerCode::parse("OAUTHBRK01")?);
    Ok(OkxOrderClient::new(cfg)?)
}

fn assert_oauth_simulated_headers(req: &CapturedHttp) {
    assert_eq!(req.header("authorization"), Some(OAUTH_BEARER));
    assert_eq!(req.header("x-simulated-trading"), Some("1"));
    assert_eq!(req.header("ok-access-key"), None);
    assert_eq!(req.header("ok-access-sign"), None);
    assert_eq!(req.header("ok-access-timestamp"), None);
    assert_eq!(req.header("ok-access-passphrase"), None);
}

#[test]
fn okx_oauth_single_order_and_cancel_send_simulated_header() -> TestResult {
    let clock = fixed_clock()?;
    let server = MockOkxOrderServer::start(vec![
        single_ack("ord-oauth-1", "oauth1"),
        ServerReply::Json {
            status: 200,
            body: r#"{"code":"0","msg":"","data":[{"ordId":"ord-oauth-1","clOrdId":"oauth1","sCode":"0","sMsg":""}]}"#.to_owned(),
        },
    ])?;
    let client = oauth_client(&server.origin)?;
    let ledger = InMemoryOrderLedger::new();
    let rt = runtime()?;

    let demo_scope = okx_scope(Product::Linear, Mode::Demo);
    let demo_policy = okx_policy(&demo_scope, "200000", 1)?;
    let single_req = swap_order(
        OkxOrderType::Limit,
        Some("40000"),
        false,
        Some("oauth1"),
        Vec::new(),
    )?;
    let single_key = okx_intent(&demo_scope.account_ref, "BTC-USDT-SWAP", OrderSide::Buy, 1);
    let single_app = okx_order_approval(&demo_scope, &single_key, &single_req, 1)?;
    let single_guard = OkxWriteGuard {
        policy: &demo_policy,
        approval: &single_app,
        intent_key: &single_key,
        scope: &demo_scope,
    };
    drop(rt.block_on(client.submit_order(
        &single_guard,
        &single_req,
        None,
        &ledger,
        &clock,
        deadline()?,
    ))?);

    let paper_scope = okx_scope(Product::Linear, Mode::Paper);
    let paper_policy = okx_policy(&paper_scope, "200000", 1)?;
    let cancel_req = OkxCancelOrderRequest {
        inst_id: "BTC-USDT-SWAP".to_owned(),
        ord_id: Some("ord-oauth-1".to_owned()),
        cl_ord_id: None,
    };
    let cancel_key = okx_intent(&paper_scope.account_ref, "BTC-USDT-SWAP", OrderSide::Buy, 2);
    let cancel_app = okx_cancel_approval(&paper_scope, &cancel_key, &cancel_req, 1)?;
    let cancel_guard = OkxWriteGuard {
        policy: &paper_policy,
        approval: &cancel_app,
        intent_key: &cancel_key,
        scope: &paper_scope,
    };
    drop(rt.block_on(client.cancel_order(
        &cancel_guard,
        &cancel_req,
        &ledger,
        &clock,
        deadline()?,
    ))?);

    let seen = server.finish()?;
    assert_eq!(seen.len(), 2);
    let r_single = seen.first().ok_or("missing single")?;
    assert_eq!(r_single.path, "/api/v5/trade/order");
    assert_oauth_simulated_headers(r_single);
    assert_eq!(r_single.header("broker-id"), Some("OAUTHBRK01"));

    let r_cancel = seen.get(1).ok_or("missing cancel")?;
    assert_eq!(r_cancel.path, "/api/v5/trade/cancel-order");
    assert_oauth_simulated_headers(r_cancel);
    Ok(())
}

#[test]
fn okx_oauth_batch_orders_send_simulated_header_and_tag_every_row() -> TestResult {
    let clock = fixed_clock()?;
    let server = MockOkxOrderServer::start(vec![ServerReply::Json {
        status: 200,
        body: r#"{"code":"0","msg":"","data":[{"ordId":"b1","clOrdId":"row1","sCode":"0","sMsg":""},{"ordId":"b2","clOrdId":"row2","sCode":"51008","sMsg":"Insufficient balance"}]}"#.to_owned(),
    }])?;
    let client = oauth_client(&server.origin)?;
    let ledger = InMemoryOrderLedger::new();
    let paper_scope = okx_scope(Product::Linear, Mode::Paper);
    let paper_policy = okx_policy(&paper_scope, "200000", 1)?;
    let mut row1 = swap_order(OkxOrderType::Market, None, false, Some("row1"), Vec::new())?;
    row1.market_reference_px = Some(dec("45000")?);
    let rows = vec![
        row1,
        swap_order(
            OkxOrderType::Limit,
            Some("40100"),
            true,
            Some("row2"),
            Vec::new(),
        )?,
    ];
    let batch_key = okx_intent(&paper_scope.account_ref, "BTC-USDT-SWAP", OrderSide::Buy, 2);
    let batch_app = okx_batch_approval(&paper_scope, &batch_key, &rows, 1)?;
    let batch_guard = OkxWriteGuard {
        policy: &paper_policy,
        approval: &batch_app,
        intent_key: &batch_key,
        scope: &paper_scope,
    };
    let batch_out = runtime()?.block_on(client.submit_batch_orders(
        &batch_guard,
        &rows,
        None,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        batch_out,
        OkxOrderSubmitOutcome::Dispatched {
            outcome: OkxOrderDispatchOutcome::Batch(ref items),
            ..
        } if items.len() == 2
    ));

    let seen = server.finish()?;
    assert_eq!(seen.len(), 1);
    let req = seen.first().ok_or("missing batch")?;
    assert_eq!(req.path, "/api/v5/trade/batch-orders");
    assert_oauth_simulated_headers(req);
    assert_eq!(req.header("broker-id"), Some("OAUTHBRK01"));
    let parsed: Vec<Value> = serde_json::from_slice(&req.raw_body)?;
    assert_eq!(parsed.len(), 2);
    for row in &parsed {
        assert_eq!(row.get("tag").and_then(Value::as_str), Some("OAUTHBRK01"));
        assert!(row.get("market_reference_px").is_none());
        assert!(row.get("marketReferencePx").is_none());
    }
    Ok(())
}
