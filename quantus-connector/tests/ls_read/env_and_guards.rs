use qb_types::{Currency, Observed, Secret};
use quantus_connector::{
    AssetClass, Broker, BrokerConfig, ConnectorError, Instrument, LsConfig, LsEnv, LsOrdersQuery,
    LsUsVenue, Market, Mode, Product, Scope, Venue, LS_PROD_BASE_URL,
};
use serde_json::json;

use crate::{
    fixtures::{cosaq00102_us_orders, cosoq00201_us_balance, t1101_quote},
    server::{
        assert_zero_write_calls, deadline, fixed_clock, json_headers, json_ok, kr_scope, ls_cfg,
        runtime, us_page_done, us_scope, MockLsServer, MockReply, TestResult, ACCT_REF,
    },
};

#[test]
fn five_layer_prod_and_live_guards_block_with_zero_http() -> TestResult {
    let srv = MockLsServer::start(vec![])?;
    let prod_cfg = LsConfig::new(LS_PROD_BASE_URL, Secret::new("synth-ls-tok".to_owned()))
        .with_env(LsEnv::Prod);
    assert_eq!(LsEnv::Prod.prod_metadata_url(), Some(LS_PROD_BASE_URL));
    assert!(matches!(
        Broker::read_only(BrokerConfig::new().with_ls(prod_cfg)),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "ls_live_mode_forbidden"
    ));

    for bad_origin in [
        LS_PROD_BASE_URL,
        "https://openapi.ls-sec.co.kr:8080/",
        "https://ebestsec.co.kr:8080",
        "https://evil.invalid",
        "https://127.0.0.1:@evil.invalid",
        "https://127.0.0.1.",
        "ftp://127.0.0.1:8080",
    ] {
        let bad_cfg = LsConfig::new(bad_origin, Secret::new("synth-ls-tok".to_owned()));
        assert!(Broker::read_only(BrokerConfig::new().with_ls(bad_cfg)).is_err());
    }

    let broker = Broker::read_only(BrokerConfig::new().with_ls(ls_cfg(&srv.origin)))?;
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let live_scope = Scope {
        venue: Venue::Ls,
        account_ref: ACCT_REF.to_owned(),
        market: Market::Kr,
        product: Product::Spot,
        mode: Mode::Live,
        request_id: "req-ls-live".to_owned(),
    };
    let inst = Instrument {
        asset_class: AssetClass::Equity,
        product: Product::Spot,
        market: Market::Kr,
        symbol: "005930".to_owned(),
        exchange: "KRX".to_owned(),
        currency: Currency::new("KRW")?,
    };
    assert!(matches!(
        rt.block_on(broker.quote(&live_scope, &inst, &clock, deadline()?)),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "ls_live_mode_forbidden"
    ));
    assert!(matches!(
        rt.block_on(broker.ls_rules(&live_scope, &inst, &clock, deadline()?)),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "ls_live_mode_forbidden"
    ));
    assert!(matches!(
        rt.block_on(broker.balances(&live_scope, &clock, deadline()?)),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "ls_live_mode_forbidden"
    ));
    assert!(matches!(
        rt.block_on(broker.ls_positions(&live_scope, &clock, deadline()?)),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "ls_live_mode_forbidden"
    ));
    assert!(matches!(
        rt.block_on(broker.ls_orders(&live_scope, &LsOrdersQuery::all(), &clock, deadline()?)),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "ls_live_mode_forbidden"
    ));
    assert!(matches!(
        rt.block_on(broker.ls_verify_account(&live_scope, &clock, deadline()?)),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "ls_live_mode_forbidden"
    ));
    let seen = srv.finish()?;
    assert!(seen.is_empty());
    Ok(())
}

#[test]
fn config_locks_secret_redaction_and_validation() -> TestResult {
    let mk_cfg = || {
        LsConfig::new(
            "http://127.0.0.1:9999",
            Secret::new("top-secret-ls-bearer-token".to_owned()),
        )
    };
    let cfg = mk_cfg();
    assert!(!cfg.allow_overseas);
    assert!(!cfg.is_integrated);
    assert_eq!(cfg.max_pages, 20);
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("top-secret-ls-bearer-token"));
    assert!(dbg.contains("[REDACTED]"));

    let empty_tok = LsConfig::new("http://127.0.0.1:9999", Secret::new("   ".to_owned()));
    assert!(Broker::read_only(BrokerConfig::new().with_ls(empty_tok)).is_err());

    let bad_mac = mk_cfg().with_mac_address("0123456789ABCDEF");
    assert!(Broker::read_only(BrokerConfig::new().with_ls(bad_mac)).is_err());

    let bad_pages = mk_cfg().with_max_pages(21);
    assert!(Broker::read_only(BrokerConfig::new().with_ls(bad_pages)).is_err());

    let integrated = cfg.with_is_integrated(true);
    assert!(Broker::read_only(BrokerConfig::new().with_ls(integrated)).is_err());
    Ok(())
}

#[test]
fn redirect_not_followed_duplicate_json_rejected_and_ls_read_success_codes_honored() -> TestResult {
    let dup_json =
        r#"{"rsp_cd":"00000","rsp_cd":"00000","t1101OutBlock":{"shcode":"005930","price":72500}}"#;
    let srv = MockLsServer::start(vec![
        MockReply::Redirect {
            location: "https://openapi.ls-sec.co.kr:8080/stock/market-data".to_owned(),
        },
        MockReply::DropTcp,
        json_ok(dup_json),
        us_page_done(cosoq00201_us_balance("00001", json!([]))),
        us_page_done(cosaq00102_us_orders("00136", json!([]))),
        json_headers(
            200,
            t1101_quote("72400", "72500").replace("\"00000\"", "\"0\""),
            "",
        ),
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_ls(ls_cfg(&srv.origin)))?;
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let kr_sc = kr_scope();
    let us_sc = us_scope();
    let inst = Instrument {
        asset_class: AssetClass::Equity,
        product: Product::Spot,
        market: Market::Kr,
        symbol: "005930".to_owned(),
        exchange: "KRX".to_owned(),
        currency: Currency::new("KRW")?,
    };

    let redir = rt.block_on(broker.quote(&kr_sc, &inst, &clock, deadline()?))?;
    assert!(matches!(redir, Observed::Unknown { ref reason } if reason.contains("302")));

    let drop_res = rt.block_on(broker.quote(&kr_sc, &inst, &clock, deadline()?))?;
    assert!(matches!(drop_res, Observed::Unknown { .. }));

    let dup_res = rt.block_on(broker.quote(&kr_sc, &inst, &clock, deadline()?))?;
    assert!(matches!(
        dup_res,
        Observed::Unknown { ref reason } if reason == "ls_duplicate_json_key"
    ));

    let us_bal = rt.block_on(broker.balances(&us_sc, &clock, deadline()?))?;
    assert!(matches!(us_bal, Observed::Known(ref b) if b.entries.len() == 1));

    let us_ord = rt.block_on(broker.ls_orders(
        &us_sc,
        &LsOrdersQuery {
            symbol: None,
            us_venue: Some(LsUsVenue::Nasdaq),
            ord_dt: Some("20261127".to_owned()),
        },
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(us_ord, Observed::Known(ref o) if o.orders.is_empty()));

    let kr_q = rt.block_on(broker.quote(&kr_sc, &inst, &clock, deadline()?))?;
    assert!(matches!(kr_q, Observed::Known(ref q) if q.price.amount() == "72500"));

    let seen = srv.finish()?;
    assert_eq!(seen.len(), 6);
    assert_zero_write_calls(&seen);
    let first = seen.first().ok_or("missing first req")?;
    assert_eq!(
        (first.method.as_str(), first.path.as_str()),
        ("POST", "/stock/market-data")
    );
    assert_eq!(first.header("authorization"), Some("Bearer synth-ls-tok"));
    assert_eq!(first.header("mac_address"), Some("AABBCCDDEEFF"));
    assert_eq!(
        first.body_json()?.pointer("/t1101InBlock/shcode"),
        Some(&json!("005930"))
    );
    Ok(())
}
