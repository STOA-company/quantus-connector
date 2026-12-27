mod balance_tests;
mod server;

use qb_types::{Currency, Observed, Price, Qty};
use quantus_connector::{
    Broker, BrokerConfig, ConnectorError, KisOrderStatus, KisUsOrderLookup, Mode,
};

use crate::server::{
    deadline, fixed_clock, json_reply, runtime, us_config, us_scope, KisUsCcnlEnvelope,
    KisUsCcnlWireRow, Reply, TestResult, UsLoopbackServer,
};

#[test]
fn us_mock_ledger_all_rows_filters_pagination_dedup_and_cancel_row_exclusion() -> TestResult {
    let (clock, expected_ts) = fixed_clock()?;
    let open_row = KisUsCcnlWireRow::new("7", "AAPL", "3", "0", "3", "00", "20261030");
    let partial_row = KisUsCcnlWireRow::new("8", "MSFT", "4", "1", "3", "00", "20261030");
    let filled_row = KisUsCcnlWireRow::new("9", "AAPL", "2", "2", "0", "00", "20261030");
    let mut cancel_req_row = KisUsCcnlWireRow::new("10", "AAPL", "3", "0", "3", "02", "20261030");
    cancel_req_row.orgn_odno = "7".to_owned();
    cancel_req_row.prcs_stat_name = "접수".to_owned();

    let page1 = KisUsCcnlEnvelope::ok(vec![open_row.clone(), cancel_req_row], "NK2", "FK2");
    let page2 = KisUsCcnlEnvelope::ok(vec![open_row, partial_row, filled_row], "", "");

    let server = UsLoopbackServer::start(vec![
        json_reply(&page1, "VTTS3035R", Some("M"))?,
        json_reply(&page2, "VTTS3035R", Some("D"))?,
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kis(us_config(&server.origin)))?;

    let observed = runtime()?.block_on(broker.kis_us_mock_open_orders(
        &us_scope(Mode::Paper),
        None,
        None,
        &clock,
        deadline()?,
    ))?;
    let captured = server.finish()?;

    let Observed::Known(snap) = observed else {
        return Err(format!("expected Known, got {observed:?}").into());
    };
    assert_eq!(snap.pages_fetched, 2);
    assert_eq!(snap.observed_at, expected_ts);
    let summary: Vec<(&str, &str, KisOrderStatus)> = snap
        .orders
        .iter()
        .map(|o| (o.order_id.as_str(), o.symbol.as_str(), o.status))
        .collect();
    assert_eq!(
        summary,
        vec![
            ("7", "AAPL", KisOrderStatus::Open),
            ("8", "MSFT", KisOrderStatus::Partial),
        ]
    );

    assert_eq!(captured.len(), 2);
    let r1 = captured.first().ok_or("missing req 1")?;
    let r2 = captured.get(1).ok_or("missing req 2")?;
    assert_eq!(r1.method, "GET");
    assert_eq!(r1.header("tr_id"), Some("VTTS3035R"));
    assert_eq!(r1.header("tr_cont"), Some(""));
    assert_eq!(r2.header("tr_cont"), Some("N"));
    for param in [
        "PDNO=&",
        "ORD_STRT_DT=20261029",
        "ORD_END_DT=20261030",
        "SLL_BUY_DVSN=00",
        "CCLD_NCCS_DVSN=00",
        "OVRS_EXCG_CD=&",
        "ODNO=&",
    ] {
        assert!(
            r1.target.contains(param),
            "missing {param} in {}",
            r1.target
        );
    }
    assert!(r2.target.contains("CTX_AREA_NK200=NK2&CTX_AREA_FK200=FK2"));
    Ok(())
}

#[test]
fn us_mock_same_odno_across_two_days_requires_order_date_and_never_guesses() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let yesterday_cancelled = KisUsCcnlWireRow::new("7", "TEST", "3", "0", "0", "00", "20261029");
    let today_live = KisUsCcnlWireRow::new("7", "TEST", "5", "0", "5", "00", "20261030");
    let env = KisUsCcnlEnvelope::ok(vec![yesterday_cancelled, today_live], "", "");

    let server = UsLoopbackServer::start(vec![
        json_reply(&env, "VTTS3035R", Some("D"))?,
        json_reply(&env, "VTTS3035R", Some("D"))?,
        json_reply(&env, "VTTS3035R", Some("D"))?,
        json_reply(&env, "VTTS3035R", Some("D"))?,
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kis(us_config(&server.origin)))?;
    let rt = runtime()?;

    // Without order_date -> ambiguous across two days -> Unknown!
    let ambiguous = rt.block_on(broker.kis_us_mock_order_status(
        &us_scope(Mode::Demo),
        &KisUsOrderLookup::new("7", "TEST"),
        None,
        &clock,
        deadline()?,
    ))?;
    assert_eq!(
        ambiguous,
        Observed::Unknown {
            reason: "kis_us_ambiguous_order_date".to_owned(),
        }
    );

    // Matching today's order_date -> exact open match
    let today = rt.block_on(broker.kis_us_mock_order_status(
        &us_scope(Mode::Demo),
        &KisUsOrderLookup::new("7", "TEST").with_order_date("20261030"),
        None,
        &clock,
        deadline()?,
    ))?;
    let Observed::Known(today_row) = today else {
        return Err(format!("expected today match, got {today:?}").into());
    };
    assert_eq!(today_row.status, KisOrderStatus::Open);
    assert_eq!(today_row.order_qty, Qty::parse("5")?);
    assert_eq!(today_row.order_date.as_deref(), Some("20261030"));

    // Matching yesterday's order_date -> remaining=0, filled<ord, rvse!="02" -> Unknown (parity)
    let old = rt.block_on(broker.kis_us_mock_order_status(
        &us_scope(Mode::Demo),
        &KisUsOrderLookup::new("7", "TEST").with_order_date("20261029"),
        None,
        &clock,
        deadline()?,
    ))?;
    let Observed::Known(old_row) = old else {
        return Err(format!("expected old match, got {old:?}").into());
    };
    assert_eq!(old_row.status, KisOrderStatus::Unknown);
    assert_eq!(old_row.order_qty, Qty::parse("3")?);
    assert_eq!(old_row.fill_price, None);

    // Absent order -> Unknown
    let absent = rt.block_on(broker.kis_us_mock_order_status(
        &us_scope(Mode::Demo),
        &KisUsOrderLookup::new("404", "TEST"),
        None,
        &clock,
        deadline()?,
    ))?;
    assert_eq!(
        absent,
        Observed::Unknown {
            reason: "kis_us_order_not_found".to_owned(),
        }
    );

    assert_eq!(server.finish()?.len(), 4);
    Ok(())
}

#[test]
fn us_mock_ledger_faults_qty_overflow_conflict_disconnect_and_live_mode() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;

    let bad_qty = KisUsCcnlWireRow::new("1", "AAPL", "1", "1", "1", "00", "20261030");
    let conflict_a = KisUsCcnlWireRow::new("2", "AAPL", "3", "0", "3", "00", "20261030");
    let conflict_b = KisUsCcnlWireRow::new("2", "AAPL", "3", "1", "2", "00", "20261030");
    let ok_p1 = KisUsCcnlWireRow::new("3", "AAPL", "2", "0", "2", "00", "20261030");

    let server = UsLoopbackServer::start(vec![
        json_reply(
            &KisUsCcnlEnvelope::ok(vec![bad_qty], "", ""),
            "VTTS3035R",
            Some("D"),
        )?,
        json_reply(
            &KisUsCcnlEnvelope::ok(vec![conflict_a], "NK2", "FK2"),
            "VTTS3035R",
            Some("F"),
        )?,
        json_reply(
            &KisUsCcnlEnvelope::ok(vec![conflict_b], "", ""),
            "VTTS3035R",
            Some("D"),
        )?,
        json_reply(
            &KisUsCcnlEnvelope::ok(vec![ok_p1], "NK2", "FK2"),
            "VTTS3035R",
            Some("F"),
        )?,
        Reply::DisconnectBeforeHeaders,
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kis(us_config(&server.origin)))?;

    // Mode::Live -> HTTP 0
    let live = rt.block_on(broker.kis_us_mock_open_orders(
        &us_scope(Mode::Live),
        None,
        None,
        &clock,
        deadline()?,
    ));
    assert_eq!(
        live,
        Err(ConnectorError::Unsupported {
            reason: "kis_live_mode_forbidden".to_owned(),
        })
    );

    for expected_reason in [
        "kis_us_ledger_qty_exceeds_ord_qty",
        "kis_us_ledger_duplicate_conflict",
        "http_transport_error",
    ] {
        let obs = rt.block_on(broker.kis_us_mock_open_orders(
            &us_scope(Mode::Paper),
            None,
            None,
            &clock,
            deadline()?,
        ))?;
        assert_eq!(
            obs,
            Observed::Unknown {
                reason: expected_reason.to_owned(),
            }
        );
    }

    assert_eq!(server.finish()?.len(), 5);
    Ok(())
}

#[test]
fn us_mock_symbol_filter_filled_with_cancel_row_and_cursor_cycle() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let open_aapl = KisUsCcnlWireRow::new("7", "AAPL", "3", "0", "3", "00", "20261030");
    let open_msft = KisUsCcnlWireRow::new("8", "MSFT", "2", "0", "2", "00", "20261030");
    let filled_nvda = KisUsCcnlWireRow::new("9", "NVDA", "3", "3", "0", "00", "20261030");
    let mut cancel_nvda = KisUsCcnlWireRow::new("10", "NVDA", "3", "0", "0", "02", "20261030");
    cancel_nvda.orgn_odno = "9".to_owned();

    let env = KisUsCcnlEnvelope::ok(
        vec![open_aapl.clone(), open_msft, filled_nvda, cancel_nvda],
        "",
        "",
    );
    let cycle_p = KisUsCcnlEnvelope::ok(vec![open_aapl], "NK_LOOP", "FK_LOOP");

    let server = UsLoopbackServer::start(vec![
        json_reply(&env, "VTTS3035R", Some("D"))?,
        json_reply(&env, "VTTS3035R", Some("D"))?,
        json_reply(&cycle_p, "VTTS3035R", Some("F"))?,
        json_reply(&cycle_p, "VTTS3035R", Some("M"))?,
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kis(us_config(&server.origin)))?;

    let filtered = rt.block_on(broker.kis_us_mock_open_orders(
        &us_scope(Mode::Paper),
        Some("AAPL"),
        None,
        &clock,
        deadline()?,
    ))?;
    let Observed::Known(snap) = filtered else {
        return Err(format!("expected Known filtered, got {filtered:?}").into());
    };
    assert_eq!(snap.orders.len(), 1);
    assert_eq!(snap.orders.first().map(|o| o.order_id.as_str()), Some("7"));

    let nvda_status = rt.block_on(broker.kis_us_mock_order_status(
        &us_scope(Mode::Paper),
        &KisUsOrderLookup::new("9", "NVDA"),
        None,
        &clock,
        deadline()?,
    ))?;
    let Observed::Known(nvda) = nvda_status else {
        return Err(format!("expected Known NVDA filled, got {nvda_status:?}").into());
    };
    assert_eq!(nvda.status, KisOrderStatus::Filled);
    assert_eq!(
        nvda.fill_price,
        Some(Price::parse("190.5", Currency::new("USD")?)?)
    );

    let cycle = rt.block_on(broker.kis_us_mock_open_orders(
        &us_scope(Mode::Paper),
        None,
        None,
        &clock,
        deadline()?,
    ))?;
    assert_eq!(
        cycle,
        Observed::Unknown {
            reason: "page_cursor_cycle".to_owned(),
        }
    );
    assert_eq!(server.finish()?.len(), 4);
    Ok(())
}

#[test]
fn us_mock_multishare_fill_price_and_unexplained_partial_zero_remaining_is_unknown() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let usd = Currency::new("USD")?;

    let mut filled_3 = KisUsCcnlWireRow::new("21", "NVDA", "3", "3", "0", "00", "20261030");
    filled_3.ft_ccld_unpr3 = "215.75".to_owned();
    let mut partial_zero_rem = KisUsCcnlWireRow::new("22", "AAPL", "10", "4", "0", "", "20261030");
    partial_zero_rem.ft_ccld_unpr3 = "198.25".to_owned();
    let open_unfilled = KisUsCcnlWireRow::new("23", "MSFT", "5", "0", "5", "00", "20261030");

    let env = KisUsCcnlEnvelope::ok(vec![filled_3, partial_zero_rem, open_unfilled], "", "");
    let server = UsLoopbackServer::start(vec![
        json_reply(&env, "VTTS3035R", Some("D"))?,
        json_reply(&env, "VTTS3035R", Some("D"))?,
        json_reply(&env, "VTTS3035R", Some("D"))?,
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kis(us_config(&server.origin)))?;

    let nvda = rt.block_on(broker.kis_us_mock_order_status(
        &us_scope(Mode::Paper),
        &KisUsOrderLookup::new("21", "NVDA"),
        None,
        &clock,
        deadline()?,
    ))?;
    let Observed::Known(nvda_row) = nvda else {
        return Err(format!("expected Known NVDA row, got {nvda:?}").into());
    };
    assert_eq!(nvda_row.status, KisOrderStatus::Filled);
    assert_eq!(
        nvda_row.fill_price,
        Some(Price::parse("215.75", usd.clone())?)
    );

    let aapl = rt.block_on(broker.kis_us_mock_order_status(
        &us_scope(Mode::Paper),
        &KisUsOrderLookup::new("22", "AAPL"),
        None,
        &clock,
        deadline()?,
    ))?;
    let Observed::Known(aapl_row) = aapl else {
        return Err(format!("expected Known AAPL row, got {aapl:?}").into());
    };
    assert_eq!(aapl_row.status, KisOrderStatus::Unknown);
    assert_eq!(aapl_row.fill_price, Some(Price::parse("198.25", usd)?));

    let msft = rt.block_on(broker.kis_us_mock_order_status(
        &us_scope(Mode::Paper),
        &KisUsOrderLookup::new("23", "MSFT"),
        None,
        &clock,
        deadline()?,
    ))?;
    let Observed::Known(msft_row) = msft else {
        return Err(format!("expected Known MSFT row, got {msft:?}").into());
    };
    assert_eq!(msft_row.status, KisOrderStatus::Open);
    assert_eq!(msft_row.fill_price, None);

    assert_eq!(server.finish()?.len(), 3);
    Ok(())
}
