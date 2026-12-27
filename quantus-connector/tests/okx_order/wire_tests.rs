use std::time::Duration;

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Money, Secret,
};
use quantus_connector::{
    Market, Mode, OkxApiKeyCredentials, OkxAttachAlgoOrder, OkxAuthProfile, OkxBrokerCode,
    OkxCancelOrderRequest, OkxCancelOutcome, OkxCancelSubmitOutcome, OkxConfig, OkxNewOrderRequest,
    OkxOrderClient, OkxOrderDispatchOutcome, OkxOrderMarketSpec, OkxOrderRowOutcome,
    OkxOrderSubmitOutcome, OkxOrderType, OkxPosSide, OkxSpotTgtCcy, OkxSwapMarginMode,
    OkxWriteGuard, OrderSide, Product, Scope, Venue,
};
use rust_decimal::Decimal;
use serde_json::Value;
use time::OffsetDateTime;

use crate::{
    ledger::{
        okx_cancel_approval, okx_intent, okx_order_approval, okx_policy, InMemoryOrderLedger,
    },
    server::{
        MockOkxOrderServer, ServerReply, FIXED_UNIX_SECS, TEST_BROKER_CODE, TEST_KEY, TEST_PASS,
        TEST_SECRET,
    },
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

pub fn fixed_clock() -> Result<FixedClock, Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(FIXED_UNIX_SECS)?;
    Ok(FixedClock(UtcInstant::from_offset(dt)?))
}

pub fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub fn dec(s: &str) -> Result<Decimal, Box<dyn std::error::Error>> {
    Ok(Decimal::from_str_exact(s)?)
}

pub fn usdt(amount: &str) -> Result<Money, Box<dyn std::error::Error>> {
    Ok(Money::parse(amount, Currency::new("USDT")?)?)
}

pub fn okx_scope(product: Product, mode: Mode) -> Scope {
    Scope {
        venue: Venue::Okx,
        account_ref: "acct-okx-01".to_owned(),
        market: Market::Crypto,
        product,
        mode,
        request_id: "req-okx-ord".to_owned(),
    }
}

pub fn api_client(
    origin: &str,
    code: Option<&str>,
) -> Result<OkxOrderClient, Box<dyn std::error::Error>> {
    let auth = OkxAuthProfile::ApiKey(OkxApiKeyCredentials::new(
        Secret::new(TEST_KEY.to_owned()),
        Secret::new(TEST_SECRET.to_owned()),
        Secret::new(TEST_PASS.to_owned()),
    ));
    let mut cfg = OkxConfig::new(origin, auth);
    if let Some(raw) = code {
        cfg = cfg.with_broker_code(OkxBrokerCode::parse(raw)?);
    }
    Ok(OkxOrderClient::new(cfg)?)
}

pub fn single_ack(ord_id: &str, cl_ord_id: &str) -> ServerReply {
    ServerReply::Json {
        status: 200,
        body: format!(
            r#"{{"code":"0","msg":"","data":[{{"ordId":"{ord_id}","clOrdId":"{cl_ord_id}","sCode":"0","sMsg":"Order placed"}}]}}"#
        ),
    }
}

pub fn config_reply(lv: Option<&str>) -> ServerReply {
    let body = match lv {
        Some(v) => format!(r#"{{"code":"0","msg":"","data":[{{"acctLv":"{v}"}}]}}"#),
        None => r#"{"code":"0","msg":"","data":[{"posMode":"net_mode"}]}"#.to_owned(),
    };
    ServerReply::Json { status: 200, body }
}

pub fn swap_order(
    order_type: OkxOrderType,
    px: Option<&str>,
    reduce_only: bool,
    cl_ord_id: Option<&str>,
    attached: Vec<OkxAttachAlgoOrder>,
) -> Result<OkxNewOrderRequest, Box<dyn std::error::Error>> {
    Ok(OkxNewOrderRequest {
        inst_id: "BTC-USDT-SWAP".to_owned(),
        market_spec: OkxOrderMarketSpec::Swap {
            margin_mode: OkxSwapMarginMode::Isolated,
            reduce_only,
            pos_side: Some(OkxPosSide::Net),
        },
        side: if reduce_only {
            OrderSide::Sell
        } else {
            OrderSide::Buy
        },
        order_type,
        sz: dec("1")?,
        px: match px {
            Some(p) => Some(dec(p)?),
            None => None,
        },
        market_reference_px: None,
        cl_ord_id: cl_ord_id.map(str::to_owned),
        attach_algo_ords: attached,
        caller_tag_override: None,
        rwa_spec: None,
    })
}

pub fn spot_order(
    side: OrderSide,
    order_type: OkxOrderType,
    sz: &str,
    px: Option<&str>,
    tgt_ccy: Option<OkxSpotTgtCcy>,
    cl_ord_id: &str,
) -> Result<OkxNewOrderRequest, Box<dyn std::error::Error>> {
    Ok(OkxNewOrderRequest {
        inst_id: "BTC-USDT".to_owned(),
        market_spec: OkxOrderMarketSpec::Spot { tgt_ccy },
        side,
        order_type,
        sz: dec(sz)?,
        px: match px {
            Some(p) => Some(dec(p)?),
            None => None,
        },
        market_reference_px: None,
        cl_ord_id: Some(cl_ord_id.to_owned()),
        attach_algo_ords: Vec::new(),
        caller_tag_override: None,
        rwa_spec: None,
    })
}

pub fn submit_guarded_order(
    rt: &tokio::runtime::Runtime,
    client: &OkxOrderClient,
    ledger: &InMemoryOrderLedger,
    scope: &Scope,
    req: &OkxNewOrderRequest,
    leg_seq: u32,
) -> Result<OkxOrderSubmitOutcome, Box<dyn std::error::Error>> {
    let clock = fixed_clock()?;
    let policy = okx_policy(scope, "100000", 1)?;
    let key = okx_intent(&scope.account_ref, &req.inst_id, req.side, leg_seq);
    let app = okx_order_approval(scope, &key, req, 1)?;
    let guard = OkxWriteGuard {
        policy: &policy,
        approval: &app,
        intent_key: &key,
        scope,
    };
    Ok(rt.block_on(client.submit_order(&guard, req, None, ledger, &clock, deadline()?))?)
}

fn assert_spot_post(
    seen: &[crate::server::CapturedHttp],
    index: usize,
    expected_td_mode: &str,
    expected_tgt_ccy: Option<&str>,
) -> TestResult {
    let req = seen.get(index).ok_or("missing spot post")?;
    assert_eq!(req.method, "POST");
    let body: Value = serde_json::from_slice(&req.raw_body)?;
    assert_eq!(
        body.get("tdMode").and_then(Value::as_str),
        Some(expected_td_mode)
    );
    assert_eq!(
        body.get("tag").and_then(Value::as_str),
        Some(TEST_BROKER_CODE)
    );
    assert_eq!(body.get("tgtCcy").and_then(Value::as_str), expected_tgt_ccy);
    assert!(body.get("market_reference_px").is_none());
    assert!(body.get("marketReferencePx").is_none());
    Ok(())
}

#[test]
fn okx_spot_limit_and_market_orders_apply_measured_td_mode_tgt_ccy_and_tag() -> TestResult {
    let server = MockOkxOrderServer::start(vec![
        config_reply(Some("3")),
        single_ack("ord-spot-1", "clspot1"),
        config_reply(Some("1")),
        single_ack("ord-spot-2", "clspot2"),
        config_reply(Some("2")),
        single_ack("ord-spot-3", "clspot3"),
    ])?;
    let client = api_client(&server.origin, Some(TEST_BROKER_CODE))?;
    let ledger = InMemoryOrderLedger::new();
    let rt = runtime()?;
    let scope = okx_scope(Product::Spot, Mode::Demo);

    let o1 = spot_order(
        OrderSide::Buy,
        OkxOrderType::Limit,
        "0.01",
        Some("50000"),
        None,
        "clspot1",
    )?;
    let out1 = submit_guarded_order(&rt, &client, &ledger, &scope, &o1, 1)?;
    assert!(matches!(
        out1,
        OkxOrderSubmitOutcome::Dispatched {
            outcome: OkxOrderDispatchOutcome::Single(OkxOrderRowOutcome::Accepted {
                ref ord_id,
                ref cl_ord_id,
            }),
            record: Some(_),
            ..
        } if ord_id == "ord-spot-1" && cl_ord_id.as_deref() == Some("clspot1")
    ));
    let o2 = spot_order(
        OrderSide::Buy,
        OkxOrderType::Market,
        "100",
        None,
        Some(OkxSpotTgtCcy::QuoteCcy),
        "clspot2",
    )?;
    drop(submit_guarded_order(&rt, &client, &ledger, &scope, &o2, 2)?);
    let mut o3 = spot_order(
        OrderSide::Sell,
        OkxOrderType::Market,
        "0.5",
        None,
        None,
        "clspot3",
    )?;
    o3.market_reference_px = Some(dec("50000")?);
    drop(submit_guarded_order(&rt, &client, &ledger, &scope, &o3, 3)?);

    let seen = server.finish()?;
    assert_eq!(seen.len(), 6);
    assert!(seen.iter().all(|req| req.api_sig_valid));
    assert_spot_post(&seen, 1, "cross", None)?;
    assert_spot_post(&seen, 3, "cash", Some("quote_ccy"))?;
    assert_spot_post(&seen, 5, "cash", Some("base_ccy"))?;
    Ok(())
}

#[test]
fn okx_swap_ioc_attached_algo_without_inner_tag_and_untagged_cancel() -> TestResult {
    let clock = fixed_clock()?;
    let server = MockOkxOrderServer::start(vec![
        single_ack("ord-swap-ioc", "clswapioc1"),
        ServerReply::Json {
            status: 200,
            body: r#"{"code":"0","msg":"","data":[{"ordId":"ord-swap-ioc","clOrdId":"clswapioc1","sCode":"0","sMsg":""}]}"#.to_owned(),
        },
    ])?;
    let client = api_client(&server.origin, Some(TEST_BROKER_CODE))?;
    let ledger = InMemoryOrderLedger::new();
    let rt = runtime()?;
    let scope = okx_scope(Product::Linear, Mode::Paper);
    let policy = okx_policy(&scope, "100000", 1)?;

    let swap_ioc = swap_order(
        OkxOrderType::Ioc,
        Some("40000"),
        true,
        Some("clswapioc1"),
        vec![OkxAttachAlgoOrder {
            tp_trigger_px: Some(dec("41000")?),
            sl_trigger_px: Some(dec("39000")?),
        }],
    )?;
    let preview = client.build_single_order_wire(&swap_ioc, None)?;
    assert_eq!(preview.path(), "/api/v5/trade/order");
    assert!(!preview.is_batch());
    assert_eq!(preview.broker_id_header(), Some(TEST_BROKER_CODE));
    assert!(!preview.body().is_empty());
    drop(submit_guarded_order(
        &rt, &client, &ledger, &scope, &swap_ioc, 1,
    )?);

    let cancel_req = OkxCancelOrderRequest {
        inst_id: "BTC-USDT-SWAP".to_owned(),
        ord_id: Some("ord-swap-ioc".to_owned()),
        cl_ord_id: None,
    };
    let cancel_key = okx_intent(&scope.account_ref, "BTC-USDT-SWAP", OrderSide::Sell, 2);
    let cancel_app = okx_cancel_approval(&scope, &cancel_key, &cancel_req, 1)?;
    let cancel_guard = OkxWriteGuard {
        policy: &policy,
        approval: &cancel_app,
        intent_key: &cancel_key,
        scope: &scope,
    };
    let cancel_out =
        rt.block_on(client.cancel_order(&cancel_guard, &cancel_req, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        cancel_out,
        OkxCancelSubmitOutcome::Dispatched {
            outcome: OkxCancelOutcome::CancelAck {
                ord_id: Some(ref oid),
                cl_ord_id: Some(ref cid),
            },
            record: Some(_),
            ..
        } if oid == "ord-swap-ioc" && cid == "clswapioc1"
    ));

    let seen = server.finish()?;
    assert_eq!(seen.len(), 2);
    let ioc_req = seen.first().ok_or("missing ioc")?;
    assert!(ioc_req.api_sig_valid);
    assert_eq!(ioc_req.header("broker-id"), Some(TEST_BROKER_CODE));
    let ioc_json: Value = serde_json::from_slice(&ioc_req.raw_body)?;
    assert_eq!(ioc_json.get("ordType").and_then(Value::as_str), Some("ioc"));
    let algo = ioc_json
        .get("attachAlgoOrds")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_object)
        .ok_or("missing attachAlgoOrds[0]")?;
    assert!(algo.get("tag").is_none());

    let cancel_http = seen.get(1).ok_or("missing cancel")?;
    assert_eq!(cancel_http.path, "/api/v5/trade/cancel-order");
    let cancel_json: Value = serde_json::from_slice(&cancel_http.raw_body)?;
    assert!(cancel_json.get("tag").is_none());
    Ok(())
}
