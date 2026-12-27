use qb_types::Observed;
use quantus_connector::{Broker, BrokerConfig, KisDailyOrderQuery, Mode, KIS_MAX_PAGES};

use crate::server::{
    deadline, fixed_clock, kis_config, kr_scope, ok_page_reply, redirect_reply, runtime,
    KisDailyEnvelope, KisDailyWireRow, KisLoopbackServer, Reply, TestResult,
};

const TRADE_DATE: &str = "20261122";

#[test]
fn unknown_tr_cont_and_max_pages_limit_return_unknown() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let row = KisDailyWireRow::new(TRADE_DATE, "301", "005930", "5", "2", "3", "N");
    let rt = runtime()?;
    let query = KisDailyOrderQuery::all_for_date(TRADE_DATE);

    let s1 = KisLoopbackServer::start(vec![ok_page_reply(
        &KisDailyEnvelope::ok(vec![row], "FK1", "NK1"),
        Some("X"),
    )?])?;
    let b1 = Broker::read_only(BrokerConfig::new().with_kis(kis_config(&s1.origin)))?;
    let r1 = rt.block_on(b1.kis_daily_orders_reconcile(
        &kr_scope(Mode::Paper),
        &query,
        &clock,
        deadline()?,
    ))?;
    assert_eq!(
        r1,
        Observed::Unknown {
            reason: "kis_invalid_tr_cont".to_owned(),
        }
    );
    assert_eq!(s1.finish()?.len(), 1);

    let mut twenty_pages = Vec::with_capacity(KIS_MAX_PAGES);
    for idx in 1..=KIS_MAX_PAGES {
        twenty_pages.push(ok_page_reply(
            &KisDailyEnvelope::ok(
                vec![KisDailyWireRow::new(
                    TRADE_DATE,
                    &format!("4{idx:02}"),
                    "005930",
                    "1",
                    "1",
                    "0",
                    "N",
                )],
                &format!("FK{idx}"),
                &format!("NK{idx}"),
            ),
            Some("M"),
        )?);
    }
    let s2 = KisLoopbackServer::start(twenty_pages)?;
    let b2 = Broker::read_only(BrokerConfig::new().with_kis(kis_config(&s2.origin)))?;
    let r2 = rt.block_on(b2.kis_daily_orders_reconcile(
        &kr_scope(Mode::Paper),
        &query,
        &clock,
        deadline()?,
    ))?;
    assert_eq!(
        r2,
        Observed::Unknown {
            reason: "page_limit_exceeded".to_owned(),
        }
    );
    assert_eq!(s2.finish()?.len(), KIS_MAX_PAGES);
    Ok(())
}

#[test]
fn cursor_cycle_and_missing_continuation_cursor_return_unknown() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let row = KisDailyWireRow::new(TRADE_DATE, "301", "005930", "5", "2", "3", "N");
    let rt = runtime()?;
    let query = KisDailyOrderQuery::all_for_date(TRADE_DATE);

    let server = KisLoopbackServer::start(vec![
        ok_page_reply(
            &KisDailyEnvelope::ok(vec![row.clone()], "FK_A", "NK_A"),
            Some("F"),
        )?,
        ok_page_reply(
            &KisDailyEnvelope::ok(vec![row.clone()], "FK_A", "NK_A"),
            Some("M"),
        )?,
        ok_page_reply(&KisDailyEnvelope::ok(vec![row], "", ""), Some("F"))?,
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kis(kis_config(&server.origin)))?;

    let cycle = rt.block_on(broker.kis_daily_orders_reconcile(
        &kr_scope(Mode::Paper),
        &query,
        &clock,
        deadline()?,
    ))?;
    assert_eq!(
        cycle,
        Observed::Unknown {
            reason: "page_cursor_cycle".to_owned(),
        }
    );

    let missing = rt.block_on(broker.kis_daily_orders_reconcile(
        &kr_scope(Mode::Paper),
        &query,
        &clock,
        deadline()?,
    ))?;
    assert_eq!(
        missing,
        Observed::Unknown {
            reason: "kis_missing_continuation_cursor".to_owned(),
        }
    );
    assert_eq!(server.finish()?.len(), 3);
    Ok(())
}

#[test]
fn conflict_qty_violations_rt_cd_and_date_mismatch_return_unknown() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let query = KisDailyOrderQuery::all_for_date(TRADE_DATE);

    let p1_row = KisDailyWireRow::new(TRADE_DATE, "501", "005930", "10", "4", "6", "N");
    let p2_conflict = KisDailyWireRow::new(TRADE_DATE, "501", "005930", "10", "5", "5", "N");
    let sum_exceeds = KisDailyWireRow::new(TRADE_DATE, "502", "005930", "5", "3", "3", "N");
    let fractional = KisDailyWireRow::new(TRADE_DATE, "503", "005930", "5.5", "0", "5", "N");
    let negative = KisDailyWireRow::new(TRADE_DATE, "504", "005930", "5", "0", "-1", "N");
    let wrong_date = KisDailyWireRow::new("20261121", "505", "005930", "5", "5", "0", "N");

    let mut err_env = KisDailyEnvelope::ok(Vec::new(), "", "");
    err_env.rt_cd = "1".to_owned();
    err_env.msg_cd = "OPSQ0008".to_owned();

    let server = KisLoopbackServer::start(vec![
        ok_page_reply(&KisDailyEnvelope::ok(vec![p1_row], "FK2", "NK2"), Some("F"))?,
        ok_page_reply(&KisDailyEnvelope::ok(vec![p2_conflict], "", ""), Some("D"))?,
        ok_page_reply(&KisDailyEnvelope::ok(vec![sum_exceeds], "", ""), Some("D"))?,
        ok_page_reply(&KisDailyEnvelope::ok(vec![fractional], "", ""), Some("D"))?,
        ok_page_reply(&KisDailyEnvelope::ok(vec![negative], "", ""), Some("D"))?,
        ok_page_reply(&err_env, Some("D"))?,
        ok_page_reply(&KisDailyEnvelope::ok(vec![wrong_date], "", ""), Some("D"))?,
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kis(kis_config(&server.origin)))?;

    let expected_reasons = [
        "kis_daily_order_duplicate_conflict",
        "kis_qty_sum_exceeds_ord_qty",
        "kis_fractional_ord_qty",
        "kis_negative_rmn_qty",
        "kis_rt_cd_1_OPSQ0008",
        "kis_daily_order_date_mismatch",
    ];
    for expected in expected_reasons {
        let obs = rt.block_on(broker.kis_daily_orders_reconcile(
            &kr_scope(Mode::Paper),
            &query,
            &clock,
            deadline()?,
        ))?;
        assert_eq!(
            obs,
            Observed::Unknown {
                reason: expected.to_owned(),
            }
        );
    }
    assert_eq!(server.finish()?.len(), 7);
    Ok(())
}

#[test]
fn page2_tcp_disconnect_and_redirect_return_unknown_never_partial() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let query = KisDailyOrderQuery::all_for_date(TRADE_DATE);
    let page1 = KisDailyEnvelope::ok(
        vec![KisDailyWireRow::new(
            TRADE_DATE, "601", "005930", "4", "2", "2", "N",
        )],
        "FK_P2",
        "NK_P2",
    );
    let truncated_page2 = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\ntr_cont: D\r\nContent-Length: 120\r\nConnection: close\r\n\r\n{\"rt_cd\":\"0\",\"output1\":[{\"odno\":\"602".to_vec();

    let server = KisLoopbackServer::start(vec![
        ok_page_reply(&page1, Some("F"))?,
        Reply::DisconnectBeforeHeaders,
        ok_page_reply(&page1, Some("F"))?,
        Reply::Raw(truncated_page2),
        redirect_reply(307, "http://127.0.0.1:9/redirect-target"),
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kis(kis_config(&server.origin)))?;

    for expected in [
        "http_transport_error",
        "http_transport_error",
        "kis_http_status_307",
    ] {
        let obs = rt.block_on(broker.kis_daily_orders_reconcile(
            &kr_scope(Mode::Paper),
            &query,
            &clock,
            deadline()?,
        ))?;
        assert_eq!(
            obs,
            Observed::Unknown {
                reason: expected.to_owned(),
            }
        );
    }

    let captured = server.finish()?;
    assert_eq!(captured.len(), 5);
    assert!(!captured
        .iter()
        .any(|r| r.target.contains("redirect-target")));
    Ok(())
}
