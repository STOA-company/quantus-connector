use qb_types::{Currency, Money, Observed, Qty};
use quantus_connector::{Broker, BrokerConfig, ConnectorError, Mode, KIS_MAX_PAGES};

use crate::server::{
    deadline, fixed_clock, json_reply, runtime, us_config, us_scope, KisPresentBalanceEnvelope,
    KisUsCashWireRow, KisUsHoldingWireRow, Reply, TestResult, UsLoopbackServer,
};

#[test]
fn us_mock_cash_exact_min_usd_row_and_integrated_margin_zero_http() -> TestResult {
    let (clock, expected_ts) = fixed_clock()?;
    let rt = runtime()?;
    let usd = Currency::new("USD")?;

    let env_krw_first = KisPresentBalanceEnvelope::ok(
        Vec::new(),
        vec![
            KisUsCashWireRow::new("KRW", "500000", "400000"),
            KisUsCashWireRow::new("USD", "100.50", "80.25"),
        ],
    );
    let env_deposit_smaller = KisPresentBalanceEnvelope::ok(
        Vec::new(),
        vec![KisUsCashWireRow::new("USD", "75.10", "90.00")],
    );
    let env_zero_usd = KisPresentBalanceEnvelope::ok(
        Vec::new(),
        vec![KisUsCashWireRow::new("KRW", "500000", "400000")],
    );
    let env_two_usd = KisPresentBalanceEnvelope::ok(
        Vec::new(),
        vec![
            KisUsCashWireRow::new("USD", "100", "80"),
            KisUsCashWireRow::new("USD", "90", "70"),
        ],
    );

    let server = UsLoopbackServer::start(vec![
        json_reply(&env_krw_first, "VTRP6504R", Some("D"))?,
        json_reply(&env_krw_first, "VTRP6504R", Some("D"))?,
        json_reply(&env_deposit_smaller, "VTRP6504R", Some("D"))?,
        json_reply(&env_zero_usd, "VTRP6504R", Some("D"))?,
        json_reply(&env_two_usd, "VTRP6504R", Some("D"))?,
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kis(us_config(&server.origin)))?;

    let cash1 =
        rt.block_on(broker.kis_us_mock_cash(&us_scope(Mode::Paper), &clock, deadline()?))?;
    let Observed::Known(snap1) = cash1 else {
        return Err(format!("expected Known cash1, got {cash1:?}").into());
    };
    assert_eq!(snap1.cash_available, Money::parse("80.25", usd.clone())?);
    assert_eq!(snap1.deposit, Money::parse("100.5", usd.clone())?);
    assert_eq!(snap1.withdrawable, Money::parse("80.25", usd.clone())?);
    assert_eq!(snap1.observed_at, expected_ts);

    // Unified Broker::balances also routes Venue::Kis US to VTRP6504R
    let bal = rt.block_on(broker.balances(&us_scope(Mode::Paper), &clock, deadline()?))?;
    let Observed::Known(bal_snap) = bal else {
        return Err(format!("expected Known balance, got {bal:?}").into());
    };
    let entry = bal_snap
        .entries
        .first()
        .ok_or("missing USD balance entry")?;
    assert_eq!(entry.free, Money::parse("80.25", usd.clone())?);
    assert_eq!(entry.locked, Money::parse("20.25", usd.clone())?);

    // Deposit < withdrawable -> min is deposit
    let cash2 = rt.block_on(broker.kis_us_mock_cash(&us_scope(Mode::Demo), &clock, deadline()?))?;
    let Observed::Known(snap2) = cash2 else {
        return Err(format!("expected Known cash2, got {cash2:?}").into());
    };
    assert_eq!(snap2.cash_available, Money::parse("75.1", usd)?);

    // 0 USD rows -> Unknown
    assert_eq!(
        rt.block_on(broker.kis_us_mock_cash(&us_scope(Mode::Paper), &clock, deadline()?))?,
        Observed::Unknown {
            reason: "kis_us_cash_missing_usd_row".to_owned(),
        }
    );

    // 2 USD rows -> Unknown
    assert_eq!(
        rt.block_on(broker.kis_us_mock_cash(&us_scope(Mode::Paper), &clock, deadline()?))?,
        Observed::Unknown {
            reason: "kis_us_cash_duplicate_usd_row".to_owned(),
        }
    );

    let captured = server.finish()?;
    assert_eq!(captured.len(), 5);
    for req in &captured {
        assert_eq!(req.method, "GET");
        assert!(req
            .target
            .starts_with("/uapi/overseas-stock/v1/trading/inquire-present-balance?"));
        assert_eq!(req.header("tr_id"), Some("VTRP6504R"));
    }
    Ok(())
}

#[test]
fn us_mock_integrated_margin_and_live_mode_rejected_with_zero_http() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let server = UsLoopbackServer::start(Vec::new())?;
    let intgr_broker = Broker::read_only(
        BrokerConfig::new().with_kis(us_config(&server.origin).with_integrated_margin(true)),
    )?;
    assert_eq!(
        rt.block_on(intgr_broker.kis_us_mock_cash(&us_scope(Mode::Paper), &clock, deadline()?)),
        Err(ConnectorError::Unsupported {
            reason: "kis_mock_integrated_margin_unsupported".to_owned(),
        })
    );
    let plain_broker = Broker::read_only(BrokerConfig::new().with_kis(us_config(&server.origin)))?;
    assert_eq!(
        rt.block_on(plain_broker.kis_us_mock_cash(&us_scope(Mode::Live), &clock, deadline()?)),
        Err(ConnectorError::Unsupported {
            reason: "kis_live_mode_forbidden".to_owned(),
        })
    );
    assert_eq!(
        rt.block_on(plain_broker.kis_us_mock_holdings(&us_scope(Mode::Live), &clock, deadline()?)),
        Err(ConnectorError::Unsupported {
            reason: "kis_live_mode_forbidden".to_owned(),
        })
    );
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn us_mock_holdings_multipage_dedup_distinct_exchanges_and_conflicts() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let aapl_nasd = KisUsHoldingWireRow::new("AAPL", "NASD", "2", "2");
    let aapl_nyse = KisUsHoldingWireRow::new("AAPL", "NYSE", "1", "1");
    let nvda = KisUsHoldingWireRow::new("NVDA", "NASD", "5", "4");

    let server = UsLoopbackServer::start(vec![
        json_reply(
            &KisPresentBalanceEnvelope::ok(vec![aapl_nasd.clone()], Vec::new()),
            "VTRP6504R",
            Some("F"),
        )?,
        json_reply(
            &KisPresentBalanceEnvelope::ok(vec![aapl_nasd.clone(), aapl_nyse], Vec::new()),
            "VTRP6504R",
            Some("M"),
        )?,
        json_reply(
            &KisPresentBalanceEnvelope::ok(vec![nvda], Vec::new()),
            "VTRP6504R",
            Some("D"),
        )?,
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kis(us_config(&server.origin)))?;

    let obs =
        rt.block_on(broker.kis_us_mock_holdings(&us_scope(Mode::Paper), &clock, deadline()?))?;
    let captured = server.finish()?;

    let Observed::Known(snap) = obs else {
        return Err(format!("expected Known holdings, got {obs:?}").into());
    };
    assert_eq!(snap.pages_fetched, 3);
    assert_eq!(snap.positions.len(), 3);
    let summary: Vec<(&str, &str, Qty)> = snap
        .positions
        .iter()
        .map(|p| {
            (
                p.symbol.as_str(),
                p.exchange_code.as_str(),
                p.sellable.clone(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            ("AAPL", "NASD", Qty::parse("2")?),
            ("AAPL", "NYSE", Qty::parse("1")?),
            ("NVDA", "NASD", Qty::parse("4")?),
        ]
    );

    assert_eq!(captured.len(), 3);
    assert_eq!(captured.first().and_then(|r| r.header("tr_cont")), None);
    assert_eq!(captured.get(1).and_then(|r| r.header("tr_cont")), Some("N"));
    assert_eq!(captured.get(2).and_then(|r| r.header("tr_cont")), Some("N"));
    for req in &captured {
        assert_eq!(req.header("tr_id"), Some("VTRP6504R"));
    }
    Ok(())
}

#[test]
fn us_mock_holdings_faults_conflict_fractional_page_limit_and_disconnect() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let aapl_2 = KisUsHoldingWireRow::new("AAPL", "NASD", "2", "2");
    let aapl_4 = KisUsHoldingWireRow::new("AAPL", "NASD", "4", "4");
    let fractional = KisUsHoldingWireRow::new("AAPL", "NASD", "2.57", "2.57");

    // Conflict + fractional + invalid tr_cont + page 2 disconnect
    let s1 = UsLoopbackServer::start(vec![
        json_reply(
            &KisPresentBalanceEnvelope::ok(vec![aapl_2.clone()], Vec::new()),
            "VTRP6504R",
            Some("F"),
        )?,
        json_reply(
            &KisPresentBalanceEnvelope::ok(vec![aapl_4], Vec::new()),
            "VTRP6504R",
            Some("D"),
        )?,
        json_reply(
            &KisPresentBalanceEnvelope::ok(vec![fractional], Vec::new()),
            "VTRP6504R",
            Some("D"),
        )?,
        json_reply(
            &KisPresentBalanceEnvelope::ok(vec![aapl_2.clone()], Vec::new()),
            "VTRP6504R",
            Some("X"),
        )?,
        json_reply(
            &KisPresentBalanceEnvelope::ok(vec![aapl_2.clone()], Vec::new()),
            "VTRP6504R",
            Some("F"),
        )?,
        Reply::DisconnectBeforeHeaders,
    ])?;
    let b1 = Broker::read_only(BrokerConfig::new().with_kis(us_config(&s1.origin)))?;

    for expected in [
        "kis_us_holdings_duplicate_conflict",
        "kis_fractional_ccld_qty_smtl1",
        "kis_invalid_tr_cont",
        "http_transport_error",
    ] {
        let obs =
            rt.block_on(b1.kis_us_mock_holdings(&us_scope(Mode::Paper), &clock, deadline()?))?;
        assert_eq!(
            obs,
            Observed::Unknown {
                reason: expected.to_owned(),
            }
        );
    }
    assert_eq!(s1.finish()?.len(), 6);

    // Exceeds KIS_MAX_PAGES (20)
    let mut loop_pages = Vec::with_capacity(KIS_MAX_PAGES);
    for _ in 0..KIS_MAX_PAGES {
        loop_pages.push(json_reply(
            &KisPresentBalanceEnvelope::ok(vec![aapl_2.clone()], Vec::new()),
            "VTRP6504R",
            Some("M"),
        )?);
    }
    let s2 = UsLoopbackServer::start(loop_pages)?;
    let b2 = Broker::read_only(BrokerConfig::new().with_kis(us_config(&s2.origin)))?;
    let over = rt.block_on(b2.kis_us_mock_holdings(&us_scope(Mode::Paper), &clock, deadline()?))?;
    assert_eq!(
        over,
        Observed::Unknown {
            reason: "kis_us_holdings_page_limit_exceeded".to_owned(),
        }
    );
    assert_eq!(s2.finish()?.len(), KIS_MAX_PAGES);
    Ok(())
}

#[test]
fn us_mock_holdings_rejects_sellable_exceeding_held_as_unknown() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let bad_row = KisUsHoldingWireRow::new("AAPL", "NASD", "2", "3");
    let server = UsLoopbackServer::start(vec![json_reply(
        &KisPresentBalanceEnvelope::ok(vec![bad_row], Vec::new()),
        "VTRP6504R",
        Some("D"),
    )?])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kis(us_config(&server.origin)))?;

    let obs =
        rt.block_on(broker.kis_us_mock_holdings(&us_scope(Mode::Paper), &clock, deadline()?))?;
    assert_eq!(
        obs,
        Observed::Unknown {
            reason: "kis_us_sellable_exceeds_held".to_owned(),
        }
    );
    assert_eq!(server.finish()?.len(), 1);
    Ok(())
}
