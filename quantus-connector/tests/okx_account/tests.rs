use std::time::Duration;

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Money, Observed, Secret,
};
use quantus_connector::{
    AssetBalance, AvailableBalanceSemantics, BalanceSnapshot, Broker, BrokerConfig, ConnectorError,
    Market, Mode, OkxAccountConfig, OkxAccountLevel, OkxApiKeyCredentials, OkxAuthProfile,
    OkxConfig, OkxOAuthCredentials, OkxSpotTdMode, Product, Scope, Venue,
};
use time::OffsetDateTime;

use crate::server::{
    http_reply, okx_balance_json, okx_config_json, OkxLoopbackServer, Reply, FIXED_UNIX_NANOS,
    TEST_KEY, TEST_OAUTH_TOKEN, TEST_PASSPHRASE, TEST_SECRET,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn fixed_clock() -> Result<(FixedClock, UtcInstant), Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp_nanos(FIXED_UNIX_NANOS)?;
    let instant = UtcInstant::from_offset(dt)?;
    Ok((FixedClock(instant), instant))
}

fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

fn api_key_profile() -> OkxAuthProfile {
    OkxAuthProfile::ApiKey(OkxApiKeyCredentials::new(
        Secret::new(TEST_KEY.to_owned()),
        Secret::new(TEST_SECRET.to_owned()),
        Secret::new(TEST_PASSPHRASE.to_owned()),
    ))
}

fn oauth_profile() -> OkxAuthProfile {
    OkxAuthProfile::OAuth(OkxOAuthCredentials::new(Secret::new(
        TEST_OAUTH_TOKEN.to_owned(),
    )))
}

fn okx_scope(product: Product, mode: Mode) -> Scope {
    Scope {
        venue: Venue::Okx,
        account_ref: "acct-okx-demo".to_owned(),
        market: Market::Crypto,
        product,
        mode,
        request_id: "req-okx-01".to_owned(),
    }
}

#[test]
fn okx_api_key_and_oauth_profiles_are_isolated_and_redacted() -> TestResult {
    let (clock, expected_ts) = fixed_clock()?;
    let body = okx_balance_json(
        r#"{"ccy":"ETH","availBal":"0.001050943","frozenBal":"0.0001","cashBal":"999","eq":"999"}"#,
    );
    let server = OkxLoopbackServer::start(vec![
        http_reply(200, "OK", &body),
        http_reply(200, "OK", &body),
    ])?;

    let api_cfg = OkxConfig::new(server.origin.clone(), api_key_profile());
    let api_debug = format!("{api_cfg:?}");
    assert!(!api_debug.contains(TEST_KEY));
    assert!(!api_debug.contains(TEST_SECRET));
    assert!(!api_debug.contains(TEST_PASSPHRASE));

    let oauth_cfg = OkxConfig::new(server.origin.clone(), oauth_profile());
    assert!(!format!("{oauth_cfg:?}").contains(TEST_OAUTH_TOKEN));

    let api_broker = Broker::read_only(BrokerConfig::new().with_okx(api_cfg))?;
    let oauth_broker = Broker::read_only(BrokerConfig::new().with_okx(oauth_cfg))?;
    let rt = runtime()?;
    let scope = okx_scope(Product::Spot, Mode::Demo);

    let api_obs =
        rt.block_on(api_broker.okx_available_balance(&scope, "eth", &clock, deadline()?))?;
    let oauth_obs =
        rt.block_on(oauth_broker.okx_available_balance(&scope, "ETH", &clock, deadline()?))?;
    let captured = server.finish()?;
    assert_eq!(captured.len(), 2);

    let api_req = captured.first().ok_or("missing api request")?;
    assert_eq!(api_req.method, "GET");
    assert_eq!(api_req.target, "/api/v5/account/balance?ccy=ETH");
    assert!(api_req.api_key_sig_valid);
    assert_eq!(api_req.header("x-simulated-trading"), Some("1"));
    assert_eq!(api_req.header("authorization"), None);
    assert!(!api_req.target.contains(TEST_KEY) && !api_req.target.contains(TEST_SECRET));

    let oauth_req = captured.get(1).ok_or("missing oauth request")?;
    assert_eq!(
        oauth_req.header("authorization"),
        Some("Bearer synth-okx-oauth-bearer-abc123")
    );
    assert_eq!(oauth_req.header("x-simulated-trading"), Some("1"));
    assert_eq!(oauth_req.header("ok-access-key"), None);
    assert_eq!(oauth_req.header("ok-access-sign"), None);
    assert_eq!(oauth_req.header("ok-access-timestamp"), None);
    assert_eq!(oauth_req.header("ok-access-passphrase"), None);
    assert!(!oauth_req.target.contains(TEST_OAUTH_TOKEN));

    let eth = Currency::new("ETH")?;
    let expected = Observed::Known(BalanceSnapshot {
        provider: Venue::Okx,
        market: Market::Crypto,
        product: Product::Spot,
        entries: vec![AssetBalance {
            asset: eth.clone(),
            free: Money::parse("0.001050943", eth.clone())?,
            locked: Money::parse("0.0001", eth)?,
        }],
        available_semantics: AvailableBalanceSemantics::SettlementVerified,
        observed_at: expected_ts,
    });
    assert_eq!(api_obs, expected);
    assert_eq!(oauth_obs, expected);
    Ok(())
}

#[test]
fn okx_avail_bal_remeasures_ignores_cash_bal_and_returns_zero_for_absent_asset() -> TestResult {
    let (clock, expected_ts) = fixed_clock()?;
    let r1 = okx_balance_json(
        r#"{"ccy":"ETH","availBal":"0","frozenBal":"0","cashBal":"0.0041","eq":"0.0041"}"#,
    );
    let r2 = okx_balance_json(
        r#"{"ccy":"ETH","availBal":"0.0041","frozenBal":"0","cashBal":"0.0041","eq":"0.0041"}"#,
    );
    let r3 = okx_balance_json(r#"{"ccy":"USDT","availBal":"100","frozenBal":"0"}"#);
    let server = OkxLoopbackServer::start(vec![
        http_reply(200, "OK", &r1),
        http_reply(200, "OK", &r2),
        http_reply(200, "OK", &r3),
        http_reply(200, "OK", &r3),
    ])?;
    let broker = Broker::read_only(
        BrokerConfig::new().with_okx(OkxConfig::new(server.origin.clone(), api_key_profile())),
    )?;
    let rt = runtime()?;
    let scope = okx_scope(Product::Spot, Mode::Paper);

    let first = rt.block_on(broker.okx_available_balance(&scope, "ETH", &clock, deadline()?))?;
    let second = rt.block_on(broker.okx_available_balance(&scope, "ETH", &clock, deadline()?))?;
    let absent = rt.block_on(broker.okx_available_balance(&scope, "BTC", &clock, deadline()?))?;
    let all = rt.block_on(broker.balances(&scope, &clock, deadline()?))?;
    assert_eq!(server.finish()?.len(), 4);

    let snap =
        |ccy: &str, free: &str| -> Result<Observed<BalanceSnapshot>, Box<dyn std::error::Error>> {
            let cur = Currency::new(ccy)?;
            Ok(Observed::Known(BalanceSnapshot {
                provider: Venue::Okx,
                market: Market::Crypto,
                product: Product::Spot,
                entries: vec![AssetBalance {
                    asset: cur.clone(),
                    free: Money::parse(free, cur.clone())?,
                    locked: Money::parse("0", cur)?,
                }],
                available_semantics: AvailableBalanceSemantics::SettlementVerified,
                observed_at: expected_ts,
            }))
        };
    assert_eq!(first, snap("ETH", "0")?);
    assert_eq!(second, snap("ETH", "0.0041")?);
    assert_eq!(absent, snap("BTC", "0")?);
    assert_eq!(all, snap("USDT", "100")?);
    Ok(())
}

#[test]
fn okx_balance_errors_malformed_negative_and_disconnect_return_unknown() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let neg = okx_balance_json(r#"{"ccy":"USDT","availBal":"-1.0","frozenBal":"0"}"#);
    let missing_avail = okx_balance_json(r#"{"ccy":"USDT","cashBal":"100","eq":"100"}"#);
    let server = OkxLoopbackServer::start(vec![
        http_reply(
            200,
            "OK",
            r#"{"code":"50111","msg":"Invalid OK-ACCESS-KEY","data":[]}"#,
        ),
        http_reply(
            401,
            "Unauthorized",
            r#"{"code":"50111","msg":"Invalid key","data":[]}"#,
        ),
        http_reply(500, "Internal Server Error", r#"{"msg":"boom"}"#),
        http_reply(200, "OK", r#"not-json"#),
        http_reply(200, "OK", &neg),
        http_reply(200, "OK", &missing_avail),
        Reply::DisconnectBeforeHeaders,
    ])?;
    let broker = Broker::read_only(
        BrokerConfig::new().with_okx(OkxConfig::new(server.origin.clone(), api_key_profile())),
    )?;
    let rt = runtime()?;
    let scope = okx_scope(Product::Linear, Mode::Paper);

    let expected_reasons = [
        "okx_error_50111",
        "okx_http_401_code_50111",
        "okx_http_status_500",
        "invalid_okx_json",
        "okx_negative_avail_bal",
        "okx_missing_or_non_string_avail_bal",
        "http_transport_error",
    ];
    for expected in expected_reasons {
        let obs = rt.block_on(broker.okx_available_balance(&scope, "USDT", &clock, deadline()?))?;
        assert_eq!(
            obs,
            Observed::Unknown {
                reason: expected.to_owned()
            }
        );
    }
    assert_eq!(server.finish()?.len(), expected_reasons.len());
    Ok(())
}

#[test]
fn okx_account_config_maps_acct_lv_and_rejects_unknown_without_cash_fallback() -> TestResult {
    let (clock, expected_ts) = fixed_clock()?;
    let server = OkxLoopbackServer::start(vec![
        http_reply(200, "OK", &okx_config_json(Some("1"))),
        http_reply(200, "OK", &okx_config_json(Some("2"))),
        http_reply(200, "OK", &okx_config_json(Some("3"))),
        http_reply(200, "OK", &okx_config_json(Some("4"))),
        http_reply(200, "OK", &okx_config_json(None)),
        http_reply(200, "OK", &okx_config_json(Some(""))),
        http_reply(200, "OK", &okx_config_json(Some("9"))),
        http_reply(200, "OK", &okx_config_json(Some("unknown"))),
        http_reply(
            200,
            "OK",
            r#"{"code":"50111","msg":"Invalid key","data":[]}"#,
        ),
        Reply::DisconnectBeforeHeaders,
    ])?;
    let broker = Broker::read_only(
        BrokerConfig::new().with_okx(OkxConfig::new(server.origin.clone(), api_key_profile())),
    )?;
    let rt = runtime()?;
    let scope = okx_scope(Product::Spot, Mode::Demo);

    let known_cases = [
        (OkxAccountLevel::Simple, OkxSpotTdMode::Cash),
        (OkxAccountLevel::SingleCurrencyMargin, OkxSpotTdMode::Cash),
        (OkxAccountLevel::MultiCurrencyMargin, OkxSpotTdMode::Cross),
        (OkxAccountLevel::PortfolioMargin, OkxSpotTdMode::Cross),
    ];
    for (level, td_mode) in known_cases {
        let obs = rt.block_on(broker.okx_account_config(&scope, &clock, deadline()?))?;
        assert_eq!(
            obs,
            Observed::Known(OkxAccountConfig {
                account_level: level,
                spot_td_mode: td_mode,
                pos_mode: Some("net_mode".to_owned()),
                perm: Some("read_only,trade".to_owned()),
                observed_at: expected_ts,
            })
        );
    }
    let unknown_reasons = [
        "okx_config_missing_acct_lv",
        "okx_config_empty_acct_lv",
        "okx_config_unknown_acct_lv_9",
        "okx_config_unknown_acct_lv_unknown",
        "okx_error_50111",
        "http_transport_error",
    ];
    for reason in unknown_reasons {
        let obs = rt.block_on(broker.okx_account_config(&scope, &clock, deadline()?))?;
        assert_eq!(
            obs,
            Observed::Unknown {
                reason: reason.to_owned()
            }
        );
    }
    let captured = server.finish()?;
    assert_eq!(captured.len(), 10);
    assert!(captured
        .iter()
        .all(|req| req.target == "/api/v5/account/config" && req.api_key_sig_valid));
    Ok(())
}

#[test]
fn okx_rejects_invalid_config_and_unsupported_scope_before_http() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let server = OkxLoopbackServer::start(Vec::new())?;
    let bad_oauth = Broker::read_only(BrokerConfig::new().with_okx(OkxConfig::new(
        server.origin.clone(),
        OkxAuthProfile::OAuth(OkxOAuthCredentials::new(Secret::new(String::new()))),
    )));
    assert_eq!(
        bad_oauth.err(),
        Some(ConnectorError::InvalidConfig {
            reason: "invalid_okx_oauth_access_token".to_owned()
        })
    );
    let broker = Broker::read_only(
        BrokerConfig::new().with_okx(OkxConfig::new(server.origin.clone(), api_key_profile())),
    )?;
    let rt = runtime()?;
    assert_eq!(
        rt.block_on(broker.okx_available_balance(
            &okx_scope(Product::Spot, Mode::Live),
            "USDT",
            &clock,
            deadline()?,
        )),
        Err(ConnectorError::Unsupported {
            reason: "unsupported_mode".to_owned()
        })
    );
    assert_eq!(
        rt.block_on(broker.okx_available_balance(
            &okx_scope(Product::Spot, Mode::Paper),
            "USDT&inject=1",
            &clock,
            deadline()?,
        )),
        Err(ConnectorError::InvalidConfig {
            reason: "invalid_okx_asset".to_owned()
        })
    );
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn okx_oauth_paper_config_and_duplicate_ccy_row_return_expected_results() -> TestResult {
    let (clock, expected_ts) = fixed_clock()?;
    let dup_ccy = okx_balance_json(
        r#"{"ccy":"USDT","availBal":"100","frozenBal":"0"},{"ccy":"usdt","availBal":"200","frozenBal":"0"}"#,
    );
    let server = OkxLoopbackServer::start(vec![
        http_reply(200, "OK", &okx_config_json(Some("3"))),
        http_reply(200, "OK", &dup_ccy),
    ])?;
    let oauth_broker = Broker::read_only(
        BrokerConfig::new().with_okx(OkxConfig::new(server.origin.clone(), oauth_profile())),
    )?;
    let rt = runtime()?;
    let paper_scope = okx_scope(Product::Spot, Mode::Paper);

    let cfg = rt.block_on(oauth_broker.okx_account_config(&paper_scope, &clock, deadline()?))?;
    assert_eq!(
        cfg,
        Observed::Known(OkxAccountConfig {
            account_level: OkxAccountLevel::MultiCurrencyMargin,
            spot_td_mode: OkxSpotTdMode::Cross,
            pos_mode: Some("net_mode".to_owned()),
            perm: Some("read_only,trade".to_owned()),
            observed_at: expected_ts,
        })
    );

    let dup_obs =
        rt.block_on(oauth_broker.okx_available_balance(&paper_scope, "USDT", &clock, deadline()?))?;
    assert_eq!(
        dup_obs,
        Observed::Unknown {
            reason: "okx_duplicate_ccy_row".to_owned()
        }
    );

    let captured = server.finish()?;
    assert_eq!(captured.len(), 2);
    for req in &captured {
        assert_eq!(
            req.header("authorization"),
            Some("Bearer synth-okx-oauth-bearer-abc123")
        );
        assert_eq!(req.header("x-simulated-trading"), Some("1"));
        assert_eq!(req.header("ok-access-key"), None);
        assert_eq!(req.header("ok-access-sign"), None);
        assert_eq!(req.header("ok-access-timestamp"), None);
        assert_eq!(req.header("ok-access-passphrase"), None);
    }
    Ok(())
}
