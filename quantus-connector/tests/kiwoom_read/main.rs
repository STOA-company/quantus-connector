mod balance_tests;
mod pagination_tests;
mod server;

use qb_types::{Observed, Price, Secret};
use quantus_connector::{
    issue_kiwoom_token, Broker, BrokerConfig, ConnectorError, KiwoomConfig, KiwoomCredentials,
    KiwoomEnv, KiwoomTokenIssueRequest, KiwoomTradingStatus, KiwoomUsVenue, Market, Mode, ReadOnly,
    KIWOOM_MOCK_BASE_URL, KIWOOM_PROD_BASE_URL, KIWOOM_TOKEN_EXPIRY_MARGIN_SECS,
};
use serde_json::{json, Value};

use crate::server::{
    clock_at, deadline, json_reply, kr_instrument, mock_config, raw_json_reply, runtime, scope,
    us_instrument, KiwoomLoopbackServer, MockReply, TestResult, FRESH_UNIX_SECS, TEST_APP_KEY,
    TEST_SECRET_KEY, TEST_TOKEN,
};

#[test]
fn prod_env_and_live_mode_blocked_across_read_layers_with_offline_metadata() -> TestResult {
    assert_eq!(KiwoomEnv::Mock.base_url(), KIWOOM_MOCK_BASE_URL);
    assert_eq!(KiwoomEnv::Prod.base_url(), KIWOOM_PROD_BASE_URL);
    assert_eq!(KiwoomUsVenue::Nasdaq.as_stex_tp(), "ND");
    assert_eq!(KiwoomUsVenue::Nyse.as_stex_tp(), "NY");
    assert_eq!(KiwoomUsVenue::Amex.as_stex_tp(), "NA");

    let creds = || {
        KiwoomCredentials::new(
            Secret::new(TEST_TOKEN.to_owned()),
            Secret::new(TEST_APP_KEY.to_owned()),
        )
    };
    let forbidden = Some(ConnectorError::Unsupported {
        reason: "kiwoom_live_mode_forbidden".to_owned(),
    });
    assert_eq!(
        Broker::read_only(BrokerConfig::new().with_kiwoom(KiwoomConfig::new(
            KiwoomEnv::Prod,
            KIWOOM_PROD_BASE_URL,
            creds(),
        )))
        .err(),
        forbidden
    );
    assert_eq!(
        Broker::read_only(BrokerConfig::new().with_kiwoom(KiwoomConfig::new(
            KiwoomEnv::Mock,
            KIWOOM_PROD_BASE_URL,
            creds(),
        )))
        .err(),
        forbidden
    );
    let rt = runtime()?;
    let prod_token = KiwoomTokenIssueRequest {
        env: KiwoomEnv::Prod,
        base_url: None,
        app_key: Secret::new(TEST_APP_KEY.to_owned()),
        secret_key: Secret::new(TEST_SECRET_KEY.to_owned()),
    };
    assert_eq!(
        rt.block_on(issue_kiwoom_token(&prod_token, deadline()?))
            .err(),
        forbidden
    );

    let server = KiwoomLoopbackServer::start(Vec::new())?;
    let broker: Broker<ReadOnly> =
        Broker::read_only(BrokerConfig::new().with_kiwoom(mock_config(&server.origin, None)))?;
    let live = scope(Market::Kr, Mode::Live);
    let clock = clock_at(FRESH_UNIX_SECS)?;
    let inst = kr_instrument("005930")?;
    assert_eq!(
        rt.block_on(broker.quote(&live, &inst, &clock, deadline()?))
            .err(),
        forbidden
    );
    assert_eq!(
        rt.block_on(broker.balances(&live, &clock, deadline()?))
            .err(),
        forbidden
    );
    assert_eq!(
        rt.block_on(broker.kiwoom_positions(&live, None, &clock, deadline()?))
            .err(),
        forbidden
    );
    assert_eq!(
        rt.block_on(broker.kiwoom_open_orders(&live, None, &clock, deadline()?))
            .err(),
        forbidden
    );
    assert!(server.finish()?.is_empty());
    Ok(())
}

fn token_issuance_replies() -> Result<Vec<MockReply>, Box<dyn std::error::Error>> {
    let au10001_ok = json!({
        "expires_dt": "20241107083713", "token_type": "bearer",
        "token": "issued-kiwoom-token-xyz", "return_code": 0, "return_msg": "ok"
    });
    let au10001_err = json!({
        "return_code": 8001, "return_msg": format!("raw secret leak {TEST_SECRET_KEY}")
    });
    let ka10001 = json!({
        "stk_cd": "005930", "stk_nm": "삼성전자", "cur_prc": "+74100",
        "base_pric": "74100", "return_code": 0, "return_msg": "ok"
    });
    let ka10004 = json!({
        "buy_fpr_bid": "74000", "sel_fpr_bid": "74100", "return_code": 0, "return_msg": "ok"
    });
    Ok(vec![
        json_reply(200, &au10001_ok, "")?,
        json_reply(200, &au10001_err, "")?,
        json_reply(200, &ka10001, "")?,
        json_reply(200, &ka10004, "")?,
    ])
}

#[test]
fn explicit_au10001_token_issuance_and_5min_early_expiry_zero_http_no_leak() -> TestResult {
    let server = KiwoomLoopbackServer::start(token_issuance_replies()?)?;
    let rt = runtime()?;
    let req = KiwoomTokenIssueRequest::mock(
        Secret::new(TEST_APP_KEY.to_owned()),
        Secret::new(TEST_SECRET_KEY.to_owned()),
    )
    .with_base_url(&server.origin);
    assert!(!format!("{req:?}").contains(TEST_SECRET_KEY));
    assert!(!format!("{req:?}").contains(TEST_APP_KEY));

    let Observed::Known(issued) = rt.block_on(issue_kiwoom_token(&req, deadline()?))? else {
        return Err("expected issued token".into());
    };
    assert!(!format!("{issued:?}").contains("issued-kiwoom-token-xyz"));

    let Observed::Unknown { reason } = rt.block_on(issue_kiwoom_token(&req, deadline()?))? else {
        return Err("expected Unknown on 8001".into());
    };
    assert_eq!(reason, "kiwoom_rejected_return_code_8001");
    assert!(!reason.contains(TEST_SECRET_KEY));

    let creds = issued.into_credentials(Secret::new(TEST_APP_KEY.to_owned()));
    let broker = Broker::read_only(BrokerConfig::new().with_kiwoom(KiwoomConfig::new(
        KiwoomEnv::Mock,
        &server.origin,
        creds,
    )))?;
    let kr_sc = scope(Market::Kr, Mode::Paper);
    let inst = kr_instrument("005930")?;
    let Observed::Known(quote) =
        rt.block_on(broker.quote(&kr_sc, &inst, &clock_at(FRESH_UNIX_SECS)?, deadline()?))?
    else {
        return Err("expected fresh quote".into());
    };
    assert_eq!(quote.price, Price::parse("74100", inst.currency.clone())?);

    // 20241107083713 KST = 1730936233 UTC; 5-minute early margin blocks at 1730935933 UTC (HTTP 0).
    assert_eq!(KIWOOM_TOKEN_EXPIRY_MARGIN_SECS, 300);
    let expiring = clock_at(1_730_936_233 - 300)?;
    assert_eq!(
        rt.block_on(broker.quote(&kr_sc, &inst, &expiring, deadline()?))?,
        Observed::Unknown {
            reason: "kiwoom_token_expired_or_expiring".to_owned()
        }
    );

    let seen = server.finish()?;
    assert_eq!(seen.len(), 4);
    let first = seen.first().ok_or("missing au10001")?;
    assert_eq!(first.method, "POST");
    assert_eq!(first.path, "/oauth2/token");
    assert_eq!(first.header("api-id"), None);
    let body_json: Value = serde_json::from_slice(&first.body)?;
    assert_eq!(
        body_json.get("grant_type").and_then(Value::as_str),
        Some("client_credentials")
    );
    assert_eq!(
        seen.get(2).and_then(|c| c.header("authorization")),
        Some("Bearer issued-kiwoom-token-xyz")
    );
    Ok(())
}

fn quote_test_replies() -> Result<Vec<MockReply>, Box<dyn std::error::Error>> {
    let kr_basic = json!({
        "stk_cd": "005930", "stk_nm": "삼성전자", "cur_prc": "-74100",
        "base_pric": "74100", "return_code": 0, "return_msg": "ok"
    });
    let kr_crossed = json!({
        "buy_fpr_bid": "74200", "sel_fpr_bid": "74100", "return_code": 0, "return_msg": "ok"
    });
    let us_ok = json!({
        "stex_tp": "ND", "stk_cd": "NVDA", "cur_prc": "+201.4700",
        "base_close_pric": "200.0400", "trd_susp_tp": "0", "return_code": 0, "return_msg": "ok"
    });
    let us_book = json!({
        "fpr_buy_bid": "+201.4200", "fpr_sel_bid": "+201.5300", "return_code": 0, "return_msg": "ok"
    });
    let us_susp = json!({
        "stex_tp": "ND", "stk_cd": "NVDA", "cur_prc": "+201.4700",
        "base_close_pric": "200.0400", "trd_susp_tp": "1", "return_code": 0, "return_msg": "ok"
    });
    let dup_json = r#"{"cur_prc":"74100","cur_prc":"74200","return_code":0}"#;
    Ok(vec![
        json_reply(200, &kr_basic, "")?,
        json_reply(200, &kr_crossed, "")?,
        json_reply(200, &us_ok, "")?,
        json_reply(200, &us_book, "")?,
        json_reply(200, &us_susp, "")?,
        json_reply(200, &us_book, "")?,
        raw_json_reply(200, dup_json, ""),
        MockReply::DropTcp,
    ])
}

#[test]
fn kr_and_us_quotes_handle_signs_crossed_books_trd_susp_tp_dup_keys_and_drop() -> TestResult {
    let server = KiwoomLoopbackServer::start(quote_test_replies()?)?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_kiwoom(mock_config(&server.origin, None)))?;
    let rt = runtime()?;
    let clock = clock_at(FRESH_UNIX_SECS)?;
    let kr_sc = scope(Market::Kr, Mode::Paper);
    let us_sc = scope(Market::Us, Mode::Paper);

    let kr_inst = kr_instrument("A005930")?;
    let Observed::Known(kr_snap) =
        rt.block_on(broker.kiwoom_quote(&kr_sc, &kr_inst, &clock, deadline()?))?
    else {
        return Err("expected KR quote".into());
    };
    assert_eq!(kr_snap.quote.symbol, "005930");
    assert_eq!(
        kr_snap.quote.price,
        Price::parse("74100", kr_inst.currency.clone())?
    );
    assert_eq!((kr_snap.bid, kr_snap.ask), (None, None));

    let us_inst = us_instrument("NVDA", "NASDAQ")?;
    let Observed::Known(us_snap) =
        rt.block_on(broker.kiwoom_quote(&us_sc, &us_inst, &clock, deadline()?))?
    else {
        return Err("expected US quote".into());
    };
    assert_eq!(us_snap.trading_status, KiwoomTradingStatus::Normal);
    assert_eq!(
        us_snap.bid,
        Some(Price::parse("201.42", us_inst.currency.clone())?)
    );
    assert_eq!(
        us_snap.ask,
        Some(Price::parse("201.53", us_inst.currency.clone())?)
    );

    assert_eq!(
        rt.block_on(broker.quote(&us_sc, &us_inst, &clock, deadline()?))?,
        Observed::Unknown {
            reason: "kiwoom_us_trading_suspended_or_unconfirmed".to_owned()
        }
    );
    assert_eq!(
        rt.block_on(broker.quote(&kr_sc, &kr_inst, &clock, deadline()?))?,
        Observed::Unknown {
            reason: "kiwoom_duplicate_json_key".to_owned()
        }
    );
    assert_eq!(
        rt.block_on(broker.quote(&kr_sc, &kr_inst, &clock, deadline()?))?,
        Observed::Unknown {
            reason: "http_transport_error".to_owned()
        }
    );

    let seen = server.finish()?;
    assert_eq!(seen.len(), 8);
    assert_eq!(
        seen.first().map(|r| r.path.as_str()),
        Some("/api/dostk/stkinfo")
    );
    assert_eq!(
        seen.get(1).map(|r| r.path.as_str()),
        Some("/api/dostk/mrkcond")
    );
    assert_eq!(
        seen.get(2).map(|r| r.path.as_str()),
        Some("/api/us/mrkcond")
    );
    Ok(())
}
