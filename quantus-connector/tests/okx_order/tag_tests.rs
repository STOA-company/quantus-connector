use quantus_connector::{
    ConnectorError, Mode, OkxBrokerCode, OkxNewOrderRequest, OkxOrderClient,
    OkxOrderDispatchOutcome, OkxOrderError, OkxOrderMarketSpec, OkxOrderSubmitOutcome,
    OkxOrderType, OkxWriteGuard, OrderSide, Product, Scope,
};

use crate::{
    ledger::{okx_intent, okx_order_approval, okx_policy, InMemoryOrderLedger},
    server::{MockOkxOrderServer, ServerReply, TEST_BROKER_CODE},
    wire_tests::{
        api_client, config_reply, deadline, dec, fixed_clock, okx_scope, runtime, swap_order,
    },
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn submit_once(
    rt: &tokio::runtime::Runtime,
    client: &OkxOrderClient,
    ledger: &InMemoryOrderLedger,
    scope: &Scope,
    req: &OkxNewOrderRequest,
    leg_seq: u32,
) -> Result<Result<OkxOrderSubmitOutcome, OkxOrderError>, Box<dyn std::error::Error>> {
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
    Ok(rt.block_on(client.submit_order(&guard, req, None, ledger, &clock, deadline()?)))
}

#[test]
fn rejects_bad_broker_codes_caller_override_bad_cl_ord_id_and_live() -> TestResult {
    for bad in [
        "",
        "   ",
        "bad-code",
        "has space",
        "한글",
        "XXXXXXXXXXXXXXXXX",
    ] {
        assert_eq!(
            OkxBrokerCode::parse(bad),
            Err(ConnectorError::InvalidConfig {
                reason: "invalid_okx_broker_code".to_owned()
            })
        );
    }

    let server = MockOkxOrderServer::start(Vec::new())?;
    let ledger = InMemoryOrderLedger::new();
    let rt = runtime()?;
    let scope = okx_scope(Product::Linear, Mode::Paper);
    let valid_swap = swap_order(
        OkxOrderType::Limit,
        Some("40000"),
        false,
        Some("valid1"),
        Vec::new(),
    )?;

    let no_code_client = api_client(&server.origin, None)?;
    assert_eq!(
        submit_once(&rt, &no_code_client, &ledger, &scope, &valid_swap, 1)?,
        Err(OkxOrderError::PreSendRejected {
            reason: "missing_okx_broker_code".to_owned()
        })
    );

    let client = api_client(&server.origin, Some(TEST_BROKER_CODE))?;
    let mut override_req = valid_swap.clone();
    override_req.caller_tag_override = Some("EVILTAG".to_owned());
    assert_eq!(
        submit_once(&rt, &client, &ledger, &scope, &override_req, 1)?,
        Err(OkxOrderError::PreSendRejected {
            reason: "okx_caller_tag_override_forbidden".to_owned()
        })
    );

    for bad_cl in ["", "q7-abc", "q7 abc", "한글키1", &"x".repeat(33)] {
        let bad_req = swap_order(
            OkxOrderType::Limit,
            Some("40000"),
            false,
            Some(bad_cl),
            Vec::new(),
        )?;
        assert_eq!(
            submit_once(&rt, &client, &ledger, &scope, &bad_req, 1)?,
            Err(OkxOrderError::PreSendRejected {
                reason: "invalid_okx_cl_ord_id".to_owned()
            })
        );
    }

    let live_scope = okx_scope(Product::Linear, Mode::Live);
    assert_eq!(
        submit_once(&rt, &client, &ledger, &live_scope, &valid_swap, 1)?,
        Err(OkxOrderError::PreSendRejected {
            reason: "live_mode_forbidden".to_owned()
        })
    );
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn okx_unknown_acct_lv_blocks_spot_order_and_tcp_drop_never_retries() -> TestResult {
    let server = MockOkxOrderServer::start(vec![
        config_reply(None),
        config_reply(Some("")),
        config_reply(Some("9")),
        config_reply(Some("unknown")),
        ServerReply::Json {
            status: 200,
            body: r#"{"code":"50111","msg":"Invalid key","data":[]}"#.to_owned(),
        },
        ServerReply::DropTcp,
    ])?;
    let client = api_client(&server.origin, Some(TEST_BROKER_CODE))?;
    let ledger = InMemoryOrderLedger::new();
    let rt = runtime()?;
    let spot_scope = okx_scope(Product::Spot, Mode::Demo);
    let spot_req = OkxNewOrderRequest {
        inst_id: "BTC-USDT".to_owned(),
        market_spec: OkxOrderMarketSpec::Spot { tgt_ccy: None },
        side: OrderSide::Buy,
        order_type: OkxOrderType::Limit,
        sz: dec("0.01")?,
        px: Some(dec("50000")?),
        market_reference_px: None,
        cl_ord_id: Some("x".repeat(32)),
        attach_algo_ords: Vec::new(),
        caller_tag_override: None,
        rwa_spec: None,
    };

    for reason in [
        "okx_spot_acct_lv_unknown:okx_config_missing_acct_lv",
        "okx_spot_acct_lv_unknown:okx_config_empty_acct_lv",
        "okx_spot_acct_lv_unknown:okx_config_unknown_acct_lv_9",
        "okx_spot_acct_lv_unknown:okx_config_unknown_acct_lv_unknown",
        "okx_spot_acct_lv_unknown:okx_error_50111",
    ] {
        assert_eq!(
            submit_once(&rt, &client, &ledger, &spot_scope, &spot_req, 1)?,
            Err(OkxOrderError::PreSendRejected {
                reason: reason.to_owned()
            })
        );
    }

    let swap_scope = okx_scope(Product::Linear, Mode::Paper);
    let swap_req = swap_order(
        OkxOrderType::Limit,
        Some("40000"),
        false,
        Some(&"a".repeat(32)),
        Vec::new(),
    )?;
    let drop_res = submit_once(&rt, &client, &ledger, &swap_scope, &swap_req, 2)??;
    assert!(matches!(
        drop_res,
        OkxOrderSubmitOutcome::Dispatched {
            outcome: OkxOrderDispatchOutcome::Unknown { ref reason },
            record: Some(_),
            ..
        } if reason == "http_transport_error"
    ));

    let seen = server.finish()?;
    let order_posts = seen
        .iter()
        .filter(|req| req.path == "/api/v5/trade/order")
        .count();
    assert_eq!(order_posts, 1);
    Ok(())
}
