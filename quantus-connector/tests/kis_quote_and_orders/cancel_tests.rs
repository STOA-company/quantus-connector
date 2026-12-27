use qb_types::{Observed, Qty};
use quantus_connector::{
    KisAckStatus, KisCancelRequest, KisOrderClient, KisUsLedgerWindow, KisUsVenue, KisWriteError,
    KisWriteOutcome, LedgerState, Market, Mode, OrderSide,
};
use serde_json::Value;

use crate::{
    ledger::{cancel_approval, kis_intent, kis_policy, make_guard, InMemoryKisLedger},
    server::{
        deadline, fixed_clock, http_json_reply, kis_config, runtime, scope, KisOrderAckEnvelope,
        KrDailyEnvelopeWire, KrDailyRowWire, OrderLoopbackServer, TestResult, UsOpenEnvelopeWire,
        UsOpenRowWire, TEST_APP_KEY, TEST_APP_SECRET, TEST_TOKEN,
    },
};

pub(crate) fn cancel_req(
    order_id: &str,
    symbol: &str,
    qty: &str,
    trade_date: Option<&str>,
    us_venue: Option<KisUsVenue>,
) -> Result<KisCancelRequest, Box<dyn std::error::Error>> {
    Ok(KisCancelRequest {
        order_id: order_id.to_owned(),
        symbol: symbol.to_owned(),
        quantity: Qty::parse(qty)?,
        trade_date: trade_date.map(str::to_owned),
        us_venue,
    })
}

#[test]
fn single_cancel_kr_mock_end_to_end_returns_accepted_only() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let mut row_41 = KrDailyRowWire::open("20261122", "41", "005930", "7", "0", "7", None);
    row_41.ord_gno_brno = Some("99999".to_owned());
    let row_42 = KrDailyRowWire::open("20261122", "42", "005930", "3", "1", "2", Some("00101"));
    let kr_ledger = KrDailyEnvelopeWire::ok(vec![row_41, row_42]);

    let server = OrderLoopbackServer::start(vec![
        http_json_reply(200, "OK", &kr_ledger, "tr_cont: D\r\n")?,
        http_json_reply(200, "OK", &KisOrderAckEnvelope::accepted("901"), "")?,
    ])?;
    let client = KisOrderClient::new(kis_config(&server.origin, None))?;
    let client_debug = format!("{client:?}");
    assert!(!client_debug.contains(TEST_TOKEN));
    assert!(!client_debug.contains(TEST_APP_KEY));
    assert!(!client_debug.contains(TEST_APP_SECRET));

    let ledger = InMemoryKisLedger::new();
    let sc = scope(Market::Kr, Mode::Paper);
    let key = kis_intent("005930", OrderSide::Buy, 1);
    let policy = kis_policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let req = cancel_req("42", "005930", "2", Some("20261122"), None)?;
    let approval = cancel_approval(&sc, &key, &req, 1, now)?;
    let guard = make_guard(&policy, &approval, &key, &sc, None);

    let outcome =
        rt.block_on(client.cancel_order(&guard, &req, None, &ledger, &clock, deadline()?))?;
    let KisWriteOutcome::Dispatched {
        outcome: Observed::Known(rec),
        record: Some(saved),
        ..
    } = outcome
    else {
        return Err(format!("expected Dispatched Known KR cancel, got {outcome:?}").into());
    };
    assert_eq!(rec.original_order_id, "42");
    assert_eq!(rec.cancel_order_id, "901");
    assert_eq!(rec.status, KisAckStatus::Accepted);
    assert!(matches!(
        saved.state,
        LedgerState::Accepted { ref vendor_id, .. } if vendor_id == "901"
    ));

    let captured = server.finish()?;
    assert_eq!(captured.len(), 2);
    assert_eq!(captured.first().map(|r| r.method.as_str()), Some("GET"));
    let post = captured.get(1).ok_or("missing KR cancel POST")?;
    assert_eq!(post.method, "POST");
    assert_eq!(
        post.target,
        "/uapi/domestic-stock/v1/trading/order-rvsecncl"
    );
    assert_eq!(post.header("tr_id"), Some("VTTC0803U"));
    let body: Value = serde_json::from_slice(&post.body)?;
    assert_eq!(
        body.get("KRX_FWDG_ORD_ORGNO").and_then(Value::as_str),
        Some("00101")
    );
    assert_eq!(body.get("ORGN_ODNO").and_then(Value::as_str), Some("42"));
    assert_eq!(body.get("ORD_QTY").and_then(Value::as_str), Some("2"));
    Ok(())
}

#[test]
fn single_cancel_us_mock_matches_only_open_today_row_and_returns_accepted() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let us_ledger = UsOpenEnvelopeWire::ok(vec![
        UsOpenRowWire::row("7", "AAPL", "3", "3", "0", "20261029", "NASD"),
        UsOpenRowWire::row("7", "AAPL", "3", "1", "2", "20261030", "NASD"),
    ]);

    let server = OrderLoopbackServer::start(vec![
        http_json_reply(200, "OK", &us_ledger, "tr_cont: D\r\n")?,
        http_json_reply(200, "OK", &KisOrderAckEnvelope::accepted("902"), "")?,
    ])?;
    let client = KisOrderClient::new(kis_config(&server.origin, Some(KisUsVenue::Nasdaq)))?;
    let ledger = InMemoryKisLedger::new();
    let sc = scope(Market::Us, Mode::Demo);
    let key = kis_intent("AAPL", OrderSide::Buy, 1);
    let policy = kis_policy(Market::Us, Mode::Demo, 1, "1000")?;
    let req = cancel_req("7", "AAPL", "2", None, Some(KisUsVenue::Nasdaq))?;
    let approval = cancel_approval(&sc, &key, &req, 1, now)?;
    let guard = make_guard(&policy, &approval, &key, &sc, None);
    let window = KisUsLedgerWindow::new("20261029", "20261030");

    let outcome = rt.block_on(client.cancel_order(
        &guard,
        &req,
        Some(&window),
        &ledger,
        &clock,
        deadline()?,
    ))?;
    let KisWriteOutcome::Dispatched {
        outcome: Observed::Known(rec),
        ..
    } = outcome
    else {
        return Err(format!("expected Dispatched Known US cancel, got {outcome:?}").into());
    };
    assert_eq!(rec.original_order_id, "7");
    assert_eq!(rec.cancel_order_id, "902");
    assert_eq!(rec.status, KisAckStatus::Accepted);

    let captured = server.finish()?;
    assert_eq!(captured.len(), 2);
    let post = captured.get(1).ok_or("missing US cancel POST")?;
    assert_eq!(post.method, "POST");
    assert_eq!(
        post.target,
        "/uapi/overseas-stock/v1/trading/order-rvsecncl"
    );
    assert_eq!(post.header("tr_id"), Some("VTTT1004U"));
    let body: Value = serde_json::from_slice(&post.body)?;
    assert_eq!(
        body.get("KRX_FWDG_ORD_ORGNO").and_then(Value::as_str),
        Some("06010")
    );
    assert_eq!(
        body.get("OVRS_EXCG_CD").and_then(Value::as_str),
        Some("NASD")
    );
    Ok(())
}

#[test]
fn single_cancel_refuses_ledger_mismatch_dup_excess_branch_and_us_venue_with_zero_posts(
) -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let server = OrderLoopbackServer::start(build_cancel_rejection_replies()?)?;
    let client = KisOrderClient::new(kis_config(&server.origin, Some(KisUsVenue::Nasdaq)))?;
    let ledger = InMemoryKisLedger::new();
    let kr_sc = scope(Market::Kr, Mode::Paper);
    let kr_pol = kis_policy(Market::Kr, Mode::Paper, 1, "500000")?;

    let kr_cases = [
        (
            cancel_req("99", "005930", "1", None, None)?,
            KisWriteError::Unsupported {
                reason: "kis_cancel_open_order_not_found".to_owned(),
            },
        ),
        (
            cancel_req("42", "000660", "1", None, None)?,
            KisWriteError::Unsupported {
                reason: "kis_cancel_open_order_not_found".to_owned(),
            },
        ),
        (
            cancel_req("42", "005930", "1", None, None)?,
            KisWriteError::Unsupported {
                reason: "kis_cancel_ambiguous_open_order".to_owned(),
            },
        ),
        (
            cancel_req("42", "005930", "3", None, None)?,
            KisWriteError::Unsupported {
                reason: "kis_cancel_qty_exceeds_remaining".to_owned(),
            },
        ),
        (
            cancel_req("42", "005930", "1", None, None)?,
            KisWriteError::LedgerUnavailable {
                reason: "kis_cancel_missing_branch_id".to_owned(),
            },
        ),
    ];
    for (idx, (req, expected)) in kr_cases.iter().enumerate() {
        let key = kis_intent(&req.symbol, OrderSide::Buy, u32::try_from(idx + 1)?);
        let app = cancel_approval(&kr_sc, &key, req, 1, now)?;
        let guard = make_guard(&kr_pol, &app, &key, &kr_sc, None);
        let res = rt.block_on(client.cancel_order(&guard, req, None, &ledger, &clock, deadline()?));
        assert_eq!(res, Err(expected.clone()));
    }

    assert_us_venue_mismatch_rejections(&rt, &client, &ledger, &clock)?;

    let captured = server.finish()?;
    assert_eq!(captured.len(), 7);
    assert!(captured.iter().all(|r| r.method == "GET"));
    Ok(())
}

fn build_cancel_rejection_replies() -> Result<Vec<crate::server::Reply>, Box<dyn std::error::Error>>
{
    let single_kr = KrDailyEnvelopeWire::ok(vec![KrDailyRowWire::open(
        "20261122",
        "42",
        "005930",
        "3",
        "1",
        "2",
        Some("00101"),
    )]);
    let mut dup_row =
        KrDailyRowWire::open("20261122", "42", "005930", "3", "1", "2", Some("00101"));
    dup_row.orgn_odno = "41".to_owned();
    let dup_kr = KrDailyEnvelopeWire::ok(vec![
        KrDailyRowWire::open("20261122", "42", "005930", "3", "1", "2", Some("00101")),
        dup_row,
    ]);
    let no_branch_kr = KrDailyEnvelopeWire::ok(vec![KrDailyRowWire::open(
        "20261122", "42", "005930", "3", "1", "2", None,
    )]);
    let nyse_us = UsOpenEnvelopeWire::ok(vec![UsOpenRowWire::row(
        "7", "AAPL", "3", "0", "3", "20261030", "NYSE",
    )]);
    let blank_excg_us = UsOpenEnvelopeWire::ok(vec![UsOpenRowWire::row(
        "7", "AAPL", "3", "0", "3", "20261030", "",
    )]);

    Ok(vec![
        http_json_reply(200, "OK", &single_kr, "tr_cont: D\r\n")?,
        http_json_reply(200, "OK", &single_kr, "tr_cont: D\r\n")?,
        http_json_reply(200, "OK", &dup_kr, "tr_cont: D\r\n")?,
        http_json_reply(200, "OK", &single_kr, "tr_cont: D\r\n")?,
        http_json_reply(200, "OK", &no_branch_kr, "tr_cont: D\r\n")?,
        http_json_reply(200, "OK", &nyse_us, "tr_cont: D\r\n")?,
        http_json_reply(200, "OK", &blank_excg_us, "tr_cont: D\r\n")?,
    ])
}

fn assert_us_venue_mismatch_rejections(
    rt: &tokio::runtime::Runtime,
    client: &KisOrderClient,
    ledger: &InMemoryKisLedger,
    clock: &qb_types::time::FixedClock,
) -> TestResult {
    let us_sc = scope(Market::Us, Mode::Paper);
    let us_pol = kis_policy(Market::Us, Mode::Paper, 1, "1000")?;
    let us_req = cancel_req("7", "AAPL", "1", None, Some(KisUsVenue::Nasdaq))?;
    let us_win = KisUsLedgerWindow::new("20261029", "20261030");
    for leg in [10_u32, 11_u32] {
        let key = kis_intent("AAPL", OrderSide::Buy, leg);
        let app = cancel_approval(&us_sc, &key, &us_req, 1, clock.0)?;
        let guard = make_guard(&us_pol, &app, &key, &us_sc, None);
        let res = rt.block_on(client.cancel_order(
            &guard,
            &us_req,
            Some(&us_win),
            ledger,
            clock,
            deadline()?,
        ));
        assert_eq!(
            res,
            Err(KisWriteError::Unsupported {
                reason: "kis_cancel_us_venue_mismatch".to_owned(),
            })
        );
    }
    Ok(())
}
