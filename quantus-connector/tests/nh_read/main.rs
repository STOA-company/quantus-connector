mod acct_type_tests;
mod market_order_id_tests;
mod mcp_helpers;
mod mcp_tests;
mod order_tests;
mod quote_tests;
mod read_tests;
mod regression_tests;
mod schemas;
mod server;

use qb_types::{Observed, Secret};
use quantus_connector::{
    issue_nh_token, Broker, BrokerConfig, ConnectorError, Market, Mode, NhBrand, NhConfig, NhEnv,
    NhTokenIssueRequest, NH_API_BASE_URL, NH_MAX_BALANCE_PAGES, NH_MOCK_BASE_URL,
    NH_N2_API_BASE_URL, NH_N2_MOCK_BASE_URL, NH_TOKEN_EXPIRY_MARGIN_SECS,
};

use crate::{
    schemas::{NhTokenErrResp, NhTokenResp},
    server::{
        deadline, expect_known, fixed_clock, instant_at, json_ok, json_reply, kr_instrument,
        nh_config, nh_creds, nh_scope, runtime, us_instrument, MockLoopbackServer, MockReply,
        TestResult, FIXED_UNIX_SECS, TEST_ACCOUNT_NO, TEST_ACCOUNT_REF, TEST_APP_KEY,
        TEST_APP_SECRET, TEST_TOKEN,
    },
};

#[test]
fn nh_five_layer_prod_host_acct_type_guards_and_secret_redaction() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let srv = MockLoopbackServer::start(vec![])?;

    assert!(matches!(
        Broker::read_only(
            BrokerConfig::new().with_nh(nh_config(&srv.origin)?.with_env(NhEnv::Prod))
        ),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "nh_live_mode_forbidden"
    ));
    let prod_tok = NhTokenIssueRequest::mock(
        &srv.origin,
        Secret::new(TEST_APP_KEY.to_owned()),
        Secret::new(TEST_APP_SECRET.to_owned()),
    )
    .with_env(NhEnv::Prod);
    assert!(matches!(
        rt.block_on(issue_nh_token(&prod_tok, &clock, deadline()?)),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "nh_live_mode_forbidden"
    ));

    for host in [
        NH_API_BASE_URL,
        NH_N2_API_BASE_URL,
        NH_MOCK_BASE_URL,
        NH_N2_MOCK_BASE_URL,
        "https://example.com",
    ] {
        assert!(Broker::read_only(BrokerConfig::new().with_nh(nh_config(host)?)).is_err());
        assert!(Broker::read_only(
            BrokerConfig::new().with_nh(nh_config(&srv.origin)?.with_auth_base_url(host))
        )
        .is_err());
        let host_tok = NhTokenIssueRequest::mock(
            host,
            Secret::new(TEST_APP_KEY.to_owned()),
            Secret::new(TEST_APP_SECRET.to_owned()),
        );
        assert!(rt
            .block_on(issue_nh_token(&host_tok, &clock, deadline()?))
            .is_err());
    }
    assert!(Broker::read_only(
        BrokerConfig::new().with_nh(nh_config(&srv.origin)?.with_acct_type("01"))
    )
    .is_err());

    let n2_cfg = nh_config(&srv.origin)?.with_brand(NhBrand::N2Plug);
    let dbg = format!("{n2_cfg:?} {prod_tok:?}");
    for secret in [
        TEST_APP_KEY,
        TEST_APP_SECRET,
        TEST_TOKEN,
        TEST_ACCOUNT_NO,
        TEST_ACCOUNT_REF,
    ] {
        assert!(!dbg.contains(secret));
    }
    assert!(dbg.contains("[REDACTED]"));
    assert_eq!(srv.finish()?.len(), 0);
    assert_eq!(
        (NH_MAX_BALANCE_PAGES, NH_TOKEN_EXPIRY_MARGIN_SECS),
        (100, 300)
    );
    Ok(())
}

#[test]
fn nh_live_scope_blocked_with_zero_http() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let srv = MockLoopbackServer::start(vec![])?;
    let n2_cfg = nh_config(&srv.origin)?.with_brand(NhBrand::N2Plug);
    let broker = Broker::read_only(BrokerConfig::new().with_nh(n2_cfg))?;
    let live = nh_scope(Market::Kr, Mode::Live);

    assert!(rt
        .block_on(broker.nh_verify_account(&live, &clock, deadline()?))
        .is_err());
    assert!(rt
        .block_on(broker.quote(&live, &kr_instrument("005930")?, &clock, deadline()?))
        .is_err());
    assert!(rt
        .block_on(broker.balances(&live, &clock, deadline()?))
        .is_err());
    assert!(rt
        .block_on(broker.nh_positions(&live, &clock, deadline()?))
        .is_err());
    assert!(rt
        .block_on(broker.nh_orders(&live, None, None, &clock, deadline()?))
        .is_err());
    assert!(rt
        .block_on(broker.quote(
            &nh_scope(Market::Us, Mode::Demo),
            &us_instrument("AAPL")?,
            &clock,
            deadline()?
        ))
        .is_err());

    assert_eq!(srv.finish()?.len(), 0);
    Ok(())
}

#[test]
fn nh_oauth_token_issue_redirect_and_expires_in_overflow_guards() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let srv = MockLoopbackServer::start(vec![
        json_reply(200, &NhTokenResp::bearer("issued-tok-77", 7_200))?,
        MockReply::Redirect {
            status: 302,
            location: "https://openapi.nhplug.com/oauth2/token".to_owned(),
        },
        json_ok(r#"{"access_token":"dup","access_token":"dup2","expires_in":600}"#),
        json_reply(
            401,
            &NhTokenErrResp {
                error: "invalid_client",
            },
        )?,
        json_reply(200, &NhTokenResp::bearer("issued-tok-max", u64::MAX))?,
        json_reply(
            200,
            &NhTokenResp::bearer("issued-tok-cap", 366 * 86_400 + 1),
        )?,
        json_ok(
            r#"{"access_token":"issued-tok-huge","token_type":"Bearer","expires_in":99999999999999999999999}"#,
        ),
    ])?;

    let req = NhTokenIssueRequest::mock(
        &srv.origin,
        Secret::new("key+a&b".to_owned()),
        Secret::new("sec=1/2".to_owned()),
    )
    .with_brand(NhBrand::N2Plug);

    let issued = expect_known(
        rt.block_on(issue_nh_token(&req, &clock, deadline()?))?,
        "token",
    )?;
    assert_eq!(issued.expires_in_secs, 7_200);
    assert!(!format!("{issued:?}").contains("issued-tok-77"));
    assert_eq!(
        issued.expires_at.utc().unix_timestamp(),
        now.utc().unix_timestamp() + 7_200
    );

    assert!(
        matches!(rt.block_on(issue_nh_token(&req, &clock, deadline()?))?, Observed::Unknown { ref reason } if reason == "nh_redirect_refused")
    );
    assert!(matches!(
        rt.block_on(issue_nh_token(&req, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_duplicate_json_key"
    ));
    assert!(
        matches!(rt.block_on(issue_nh_token(&req, &clock, deadline()?))?, Observed::Unknown { ref reason } if reason == "nh_token_http_status_401")
    );
    for _ in 0..3 {
        assert!(matches!(
            rt.block_on(issue_nh_token(&req, &clock, deadline()?))?,
            Observed::Unknown { ref reason } if reason == "nh_token_expiry_overflow"
        ));
    }

    let seen = srv.finish()?;
    assert_eq!(seen.len(), 7);
    let first = seen.first().ok_or("missing token request")?;
    assert_eq!(
        (first.method.as_str(), first.path.as_str()),
        ("POST", "/oauth2/token")
    );
    assert_eq!(
        first.header("content-type"),
        Some("application/x-www-form-urlencoded")
    );
    let body = String::from_utf8(first.body.clone())?;
    assert!(body.contains("appkey=key%2Ba%26b") && body.contains("appsecretkey=sec%3D1%2F2"));
    Ok(())
}

#[test]
fn nh_read_redirect_refusal_and_early_expiry_guard() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let srv = MockLoopbackServer::start(vec![MockReply::Redirect {
        status: 302,
        location: "https://api.nhplug.com:8443/krstock/quote/v1/currentPrice".to_owned(),
    }])?;

    let active_broker = Broker::read_only(BrokerConfig::new().with_nh(nh_config(&srv.origin)?))?;
    assert!(matches!(
        rt.block_on(active_broker.quote(
            &nh_scope(Market::Kr, Mode::Demo),
            &kr_instrument("005930")?,
            &clock,
            deadline()?,
        ))?,
        Observed::Unknown { ref reason } if reason == "nh_redirect_refused"
    ));

    let expiring = NhConfig::new(
        &srv.origin,
        Secret::new(TEST_ACCOUNT_NO.to_owned()),
        nh_creds(Some(instant_at(FIXED_UNIX_SECS + 299)?)),
    )
    .with_bound_account_ref(TEST_ACCOUNT_REF);
    let broker = Broker::read_only(BrokerConfig::new().with_nh(expiring))?;
    let blocked = rt.block_on(broker.nh_verify_account(
        &nh_scope(Market::Kr, Mode::Demo),
        &clock,
        deadline()?,
    ))?;
    assert!(
        matches!(blocked, Observed::Unknown { ref reason } if reason == "nh_token_expired_or_expiring")
    );
    assert_eq!(srv.finish()?.len(), 1);
    Ok(())
}
