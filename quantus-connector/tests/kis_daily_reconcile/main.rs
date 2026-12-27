mod fault_tests;
mod server;

use qb_types::{time::UtcInstant, Observed, Qty};
use quantus_connector::{
    Broker, BrokerConfig, ConnectorError, KisDailyOrderQuery, KisOrderStatus, Mode, ReadOnly, Venue,
};
use time::OffsetDateTime;

use crate::server::{
    deadline, fixed_clock, kis_config, kr_scope, ok_page_reply, runtime, KisDailyEnvelope,
    KisDailyWireRow, KisLoopbackServer, TestResult, FIXED_UNIX_SECS, TEST_APP_KEY, TEST_APP_SECRET,
    TEST_TOKEN,
};

const TRADE_DATE: &str = "20261122";

#[test]
fn multipage_get_wire_contract_dedup_and_all_five_order_statuses() -> TestResult {
    let (clock, expected_ts) = fixed_clock()?;
    let row_open = KisDailyWireRow::new(TRADE_DATE, "101", "005930", "10", "0", "10", "N");
    let row_partial = KisDailyWireRow::new(TRADE_DATE, "102", "005930", "10", "4", "6", "N");
    let row_filled = KisDailyWireRow::new(TRADE_DATE, "103", "000660", "5", "5", "0", "N");
    let row_cancelled = KisDailyWireRow::new(TRADE_DATE, "104", "035720", "8", "0", "0", "Y");
    let row_partial_zero_rem =
        KisDailyWireRow::new(TRADE_DATE, "105", "051910", "6", "2", "0", "N");

    let page1 = KisDailyEnvelope::ok(
        vec![row_open.clone(), row_partial.clone()],
        "FK100_P2",
        "NK100_P2",
    );
    let page2 = KisDailyEnvelope::ok(
        vec![row_partial, row_filled, row_cancelled],
        "FK100_P3",
        "NK100_P3",
    );
    let page3 = KisDailyEnvelope::ok(vec![row_partial_zero_rem], "", "");

    let server = KisLoopbackServer::start(vec![
        ok_page_reply(&page1, Some("F"))?,
        ok_page_reply(&page2, Some("M"))?,
        ok_page_reply(&page3, Some("D"))?,
    ])?;

    let cfg = kis_config(&server.origin);
    assert_secrets_redacted(&format!("{cfg:?}"));
    let broker_cfg = BrokerConfig::new().with_kis(cfg);
    assert_secrets_redacted(&format!("{broker_cfg:?}"));
    let broker: Broker<ReadOnly> = Broker::read_only(broker_cfg)?;
    assert_secrets_redacted(&format!("{broker:?}"));

    let query = KisDailyOrderQuery::all_for_date(TRADE_DATE);
    let observed = runtime()?.block_on(broker.kis_daily_orders_reconcile(
        &kr_scope(Mode::Paper),
        &query,
        &clock,
        deadline()?,
    ))?;
    let captured = server.finish()?;

    let Observed::Known(report) = observed else {
        return Err(format!("expected Known report, got {observed:?}").into());
    };
    assert_eq!(report.provider, Venue::Kis);
    assert_eq!(report.trade_date, TRADE_DATE);
    assert_eq!(report.pages_fetched, 3);
    assert!(report.complete);
    assert_eq!(report.unique_order_count, 5);
    assert_eq!(report.open_order_count, 2);
    assert_eq!(report.observed_at, expected_ts);

    let statuses: Vec<(&str, KisOrderStatus)> = report
        .orders
        .iter()
        .map(|o| (o.order_id.as_str(), o.status))
        .collect();
    assert_eq!(
        statuses,
        vec![
            ("101", KisOrderStatus::Open),
            ("102", KisOrderStatus::Partial),
            ("103", KisOrderStatus::Filled),
            ("104", KisOrderStatus::Cancelled),
            ("105", KisOrderStatus::Unknown),
        ]
    );
    let partial_zero = report.orders.get(4).ok_or("missing row 105")?;
    assert_eq!(partial_zero.filled_qty, Qty::parse("2")?);
    assert_eq!(partial_zero.remaining_qty, Qty::parse("0")?);

    assert_eq!(captured.len(), 3);
    verify_daily_requests(&captured)?;
    Ok(())
}

fn verify_daily_requests(captured: &[server::CapturedRequest]) -> TestResult {
    let expected_pages = [
        ("", "CTX_AREA_FK100=&CTX_AREA_NK100="),
        ("N", "CTX_AREA_FK100=FK100_P2&CTX_AREA_NK100=NK100_P2"),
        ("N", "CTX_AREA_FK100=FK100_P3&CTX_AREA_NK100=NK100_P3"),
    ];
    for (req, (exp_cont, exp_cursor)) in captured.iter().zip(expected_pages) {
        assert_eq!(req.method, "GET");
        assert!(req
            .target
            .starts_with("/uapi/domestic-stock/v1/trading/inquire-daily-ccld?"));
        for param in [
            "CANO=00000000",
            "ACNT_PRDT_CD=01",
            "INQR_STRT_DT=20261122",
            "INQR_END_DT=20261122",
            "SLL_BUY_DVSN_CD=00",
            "INQR_DVSN=01",
            "CCLD_DVSN=00",
            "EXCG_ID_DVSN_CD=ALL",
            exp_cursor,
        ] {
            assert!(
                req.target.contains(param),
                "missing {param} in {}",
                req.target
            );
        }
        assert_eq!(req.header("tr_id"), Some("VTTC8001R"));
        assert_eq!(req.header("tr_cont"), Some(exp_cont));
        assert_eq!(
            req.header("authorization"),
            Some(format!("Bearer {TEST_TOKEN}").as_str())
        );
        assert_eq!(req.header("appkey"), Some(TEST_APP_KEY));
        assert_eq!(req.header("appsecret"), Some(TEST_APP_SECRET));
    }
    Ok(())
}

#[test]
fn terminates_cleanly_on_e_empty_and_absent_tr_cont() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let row = KisDailyWireRow::new(TRADE_DATE, "201", "005930", "3", "3", "0", "N");
    let env = KisDailyEnvelope::ok(vec![row], "IGNORED_FK", "IGNORED_NK");
    let server = KisLoopbackServer::start(vec![
        ok_page_reply(&env, Some("E"))?,
        ok_page_reply(&env, Some(""))?,
        ok_page_reply(&env, None)?,
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kis(kis_config(&server.origin)))?;
    let query = KisDailyOrderQuery::all_for_date(TRADE_DATE);
    let rt = runtime()?;

    for _ in 0..3 {
        let obs = rt.block_on(broker.kis_daily_orders_reconcile(
            &kr_scope(Mode::Demo),
            &query,
            &clock,
            deadline()?,
        ))?;
        let Observed::Known(report) = obs else {
            return Err(format!("expected Known, got {obs:?}").into());
        };
        assert_eq!(report.pages_fetched, 1);
        assert_eq!(report.unique_order_count, 1);
    }
    assert_eq!(server.finish()?.len(), 3);
    Ok(())
}

#[test]
fn rejects_live_mode_and_expired_token_with_zero_http() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let server = KisLoopbackServer::start(Vec::new())?;
    let expired_ts =
        UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(FIXED_UNIX_SECS - 1)?)?;
    let mut cfg = kis_config(&server.origin);
    cfg.credentials = cfg.credentials.with_token_expires_at(expired_ts);
    let broker = Broker::read_only(BrokerConfig::new().with_kis(cfg))?;
    let query = KisDailyOrderQuery::all_for_date(TRADE_DATE);
    let rt = runtime()?;

    let live_res = rt.block_on(broker.kis_daily_orders_reconcile(
        &kr_scope(Mode::Live),
        &query,
        &clock,
        deadline()?,
    ));
    assert_eq!(
        live_res,
        Err(ConnectorError::Unsupported {
            reason: "kis_live_mode_forbidden".to_owned(),
        })
    );

    let expired_res = rt.block_on(broker.kis_daily_orders_reconcile(
        &kr_scope(Mode::Paper),
        &query,
        &clock,
        deadline()?,
    ))?;
    assert_eq!(
        expired_res,
        Observed::Unknown {
            reason: "kis_token_expired".to_owned(),
        }
    );

    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn invalid_config_account_credentials_and_unconfigured_rejected_zero_http() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let bad_cano = quantus_connector::KisConfig::new(
        "http://127.0.0.1:8080",
        quantus_connector::KisCredentials::new(
            qb_types::Secret::new(TEST_TOKEN.to_owned()),
            qb_types::Secret::new(TEST_APP_KEY.to_owned()),
            qb_types::Secret::new(TEST_APP_SECRET.to_owned()),
        ),
        quantus_connector::KisAccount::new("1234", "01"),
    );
    assert_eq!(
        Broker::read_only(BrokerConfig::new().with_kis(bad_cano)).err(),
        Some(ConnectorError::InvalidConfig {
            reason: "invalid_kis_cano".to_owned(),
        })
    );

    let bad_token = quantus_connector::KisConfig::new(
        "http://127.0.0.1:8080",
        quantus_connector::KisCredentials::new(
            qb_types::Secret::new(String::new()),
            qb_types::Secret::new(TEST_APP_KEY.to_owned()),
            qb_types::Secret::new(TEST_APP_SECRET.to_owned()),
        ),
        quantus_connector::KisAccount::new("00000000", "01"),
    );
    assert_eq!(
        Broker::read_only(BrokerConfig::new().with_kis(bad_token)).err(),
        Some(ConnectorError::InvalidConfig {
            reason: "invalid_kis_access_token".to_owned(),
        })
    );

    let empty_broker = Broker::read_only(BrokerConfig::new())?;
    let query = KisDailyOrderQuery::all_for_date(TRADE_DATE);
    assert_eq!(
        rt.block_on(empty_broker.kis_daily_orders_reconcile(
            &kr_scope(Mode::Paper),
            &query,
            &clock,
            deadline()?,
        )),
        Err(ConnectorError::Unsupported {
            reason: "kis_not_configured".to_owned(),
        })
    );
    Ok(())
}

fn assert_secrets_redacted(text: &str) {
    assert!(!text.contains(TEST_TOKEN));
    assert!(!text.contains(TEST_APP_KEY));
    assert!(!text.contains(TEST_APP_SECRET));
}
