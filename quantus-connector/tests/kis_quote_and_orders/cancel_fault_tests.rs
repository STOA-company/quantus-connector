use qb_types::{Currency, Observed, Price};
use quantus_connector::{
    kis_cancel_fingerprint, KisOrderClient, KisWriteError, KisWriteOutcome, LedgerState, Market,
    Mode, OrderSide, PayloadFingerprint, Venue,
};
use serde_json::json;

use crate::{
    cancel_tests::cancel_req,
    ledger::{cancel_approval, kis_intent, kis_policy, make_guard, InMemoryKisLedger},
    server::{
        deadline, fixed_clock, http_json_reply, kis_config, runtime, scope, KisOrderAckEnvelope,
        KrDailyEnvelopeWire, KrDailyRowWire, OrderLoopbackServer, Reply, TestResult,
    },
};

#[test]
fn single_cancel_rejects_preflight_non_today_date_policy_and_approval_with_zero_http() -> TestResult
{
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let server = OrderLoopbackServer::start(Vec::new())?;
    let client = KisOrderClient::new(kis_config(&server.origin, None))?;
    let ledger = InMemoryKisLedger::new();
    let base_pol = kis_policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let key = kis_intent("005930", OrderSide::Buy, 1);

    let preflight_cases = [
        (
            Mode::Paper,
            cancel_req("42", "005930", "1.5", None, None)?,
            KisWriteError::Unsupported {
                reason: "kis_fractional_order_unsupported".to_owned(),
            },
        ),
        (
            Mode::Live,
            cancel_req("42", "005930", "1", None, None)?,
            KisWriteError::Unsupported {
                reason: "kis_live_mode_forbidden".to_owned(),
            },
        ),
        (
            Mode::Paper,
            cancel_req("42", "005930", "1", Some("20261121"), None)?,
            KisWriteError::Unsupported {
                reason: "kis_cancel_non_today_trade_date".to_owned(),
            },
        ),
        (
            Mode::Paper,
            cancel_req("42", "005930", "1", Some("20261123"), None)?,
            KisWriteError::Unsupported {
                reason: "kis_cancel_non_today_trade_date".to_owned(),
            },
        ),
        (
            Mode::Paper,
            cancel_req("42", "005930", "1", Some("20261399"), None)?,
            KisWriteError::InvalidConfig {
                reason: "invalid_kis_trade_date".to_owned(),
            },
        ),
    ];
    for (mode, req, expected) in preflight_cases {
        let test_sc = scope(Market::Kr, mode);
        let app = cancel_approval(&test_sc, &key, &req, 1, now)?;
        let guard = make_guard(&base_pol, &app, &key, &test_sc, None);
        assert_eq!(
            rt.block_on(client.cancel_order(&guard, &req, None, &ledger, &clock, deadline()?)),
            Err(expected)
        );
    }

    assert_cancel_guard_rejections(&rt, &client, &ledger, &clock, &base_pol)?;

    assert!(server.finish()?.is_empty());
    Ok(())
}

fn assert_cancel_guard_rejections(
    rt: &tokio::runtime::Runtime,
    client: &KisOrderClient,
    ledger: &InMemoryKisLedger,
    clock: &qb_types::time::FixedClock,
    base_pol: &quantus_connector::PolicySnapshot,
) -> TestResult {
    let sc = scope(Market::Kr, Mode::Paper);
    let key = kis_intent("005930", OrderSide::Buy, 1);
    let valid_req = cancel_req("42", "005930", "1", Some("20261122"), None)?;
    let valid_app = cancel_approval(&sc, &key, &valid_req, 1, clock.0)?;

    let mut wrong_venue = base_pol.clone();
    wrong_venue.venue = Venue::Binance;
    let g_venue = make_guard(&wrong_venue, &valid_app, &key, &sc, None);
    assert_eq!(
        rt.block_on(client.cancel_order(&g_venue, &valid_req, None, ledger, clock, deadline()?)),
        Err(KisWriteError::PolicyRejected {
            reason: "policy_venue_mismatch".to_owned(),
        })
    );

    let ref_price = Price::parse("70000", Currency::new("KRW")?)?;
    let g_ref = make_guard(base_pol, &valid_app, &key, &sc, Some(&ref_price));
    assert_eq!(
        rt.block_on(client.cancel_order(&g_ref, &valid_req, None, ledger, clock, deadline()?)),
        Err(KisWriteError::InvalidConfig {
            reason: "kis_cancel_forbids_reference_price".to_owned(),
        })
    );

    let mut bad_app = valid_app;
    bad_app.fingerprint = PayloadFingerprint::parse_hex("a".repeat(64))?;
    let g_app = make_guard(base_pol, &bad_app, &key, &sc, None);
    assert_eq!(
        rt.block_on(client.cancel_order(&g_app, &valid_req, None, ledger, clock, deadline()?)),
        Err(KisWriteError::ApprovalRejected {
            reason: "approval_fingerprint_mismatch".to_owned(),
        })
    );
    Ok(())
}

#[test]
fn single_cancel_post_faults_and_tcp_drop_idempotency_never_retry() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let server = OrderLoopbackServer::start(build_cancel_fault_replies()?)?;
    let client = KisOrderClient::new(kis_config(&server.origin, None))?;
    let ledger = InMemoryKisLedger::new();
    let sc = scope(Market::Kr, Mode::Paper);
    let pol = kis_policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let req = cancel_req("42", "005930", "1", Some("20261122"), None)?;

    for (idx, expected) in [
        "http_transport_error",
        "kis_http_status_502",
        "kis_transient_APBK1350",
        "kis_cancel_missing_odno",
    ]
    .iter()
    .enumerate()
    {
        let key = kis_intent("005930", OrderSide::Buy, u32::try_from(idx + 1)?);
        let app = cancel_approval(&sc, &key, &req, 1, now)?;
        let guard = make_guard(&pol, &app, &key, &sc, None);
        let res =
            rt.block_on(client.cancel_order(&guard, &req, None, &ledger, &clock, deadline()?))?;
        assert!(matches!(
            res,
            KisWriteOutcome::Dispatched {
                outcome: Observed::Unknown { ref reason },
                record: Some(ref saved),
                ..
            } if reason == expected && matches!(saved.state, LedgerState::Unknown { .. })
        ));
    }

    assert_cancel_retry_and_conflict(&rt, &client, &ledger, &clock, &pol, &req)?;

    let captured = server.finish()?;
    let post_count = captured.iter().filter(|r| r.method == "POST").count();
    let get_count = captured.iter().filter(|r| r.method == "GET").count();
    assert_eq!(post_count, 4);
    assert_eq!(get_count, 4);
    Ok(())
}

fn build_cancel_fault_replies() -> Result<Vec<Reply>, Box<dyn std::error::Error>> {
    let open_ledger = KrDailyEnvelopeWire::ok(vec![KrDailyRowWire::open(
        "20261122",
        "42",
        "005930",
        "3",
        "1",
        "2",
        Some("00101"),
    )]);
    let get_reply = http_json_reply(200, "OK", &open_ledger, "tr_cont: D\r\n")?;
    Ok(vec![
        get_reply.clone(),
        Reply::DisconnectBeforeHeaders,
        get_reply.clone(),
        http_json_reply(
            502,
            "Bad Gateway",
            &KisOrderAckEnvelope::error("1", "EGW00502"),
            "",
        )?,
        get_reply.clone(),
        http_json_reply(200, "OK", &KisOrderAckEnvelope::error("1", "APBK1350"), "")?,
        get_reply,
        http_json_reply(
            200,
            "OK",
            &KisOrderAckEnvelope {
                rt_cd: "0".to_owned(),
                msg_cd: "APBK0013".to_owned(),
                msg1: "ok".to_owned(),
                output: json!({"ODNO": ""}),
            },
            "",
        )?,
    ])
}

fn assert_cancel_retry_and_conflict(
    rt: &tokio::runtime::Runtime,
    client: &KisOrderClient,
    ledger: &InMemoryKisLedger,
    clock: &qb_types::time::FixedClock,
    pol: &quantus_connector::PolicySnapshot,
    req: &quantus_connector::KisCancelRequest,
) -> TestResult {
    let sc = scope(Market::Kr, Mode::Paper);
    let key1 = kis_intent("005930", OrderSide::Buy, 1);
    let app1 = cancel_approval(&sc, &key1, req, 1, clock.0)?;
    let guard1 = make_guard(pol, &app1, &key1, &sc, None);
    let retry = rt.block_on(client.cancel_order(&guard1, req, None, ledger, clock, deadline()?))?;
    assert!(matches!(
        retry,
        KisWriteOutcome::AlreadyRecorded { ref record }
            if record.attempt_id == 1 && matches!(record.state, LedgerState::Unknown { .. })
    ));

    let changed_req = cancel_req("42", "005930", "2", Some("20261122"), None)?;
    let changed_fp = kis_cancel_fingerprint(&sc, &key1, &changed_req)?;
    let changed_app = cancel_approval(&sc, &key1, &changed_req, 1, clock.0)?;
    let changed_guard = make_guard(pol, &changed_app, &key1, &sc, None);
    let conflict = rt.block_on(client.cancel_order(
        &changed_guard,
        &changed_req,
        None,
        ledger,
        clock,
        deadline()?,
    ));
    assert!(matches!(
        conflict,
        Err(KisWriteError::Conflict(ref detail)) if detail.requested_fingerprint == changed_fp
    ));
    Ok(())
}

#[test]
fn single_cancel_aborts_with_zero_posts_when_open_order_ledger_get_fails() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let server = OrderLoopbackServer::start(vec![Reply::DisconnectBeforeHeaders])?;
    let client = KisOrderClient::new(kis_config(&server.origin, None))?;
    let ledger = InMemoryKisLedger::new();
    let sc = scope(Market::Kr, Mode::Paper);
    let pol = kis_policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let key = kis_intent("005930", OrderSide::Buy, 1);
    let req = cancel_req("42", "005930", "1", Some("20261122"), None)?;
    let app = cancel_approval(&sc, &key, &req, 1, now)?;
    let guard = make_guard(&pol, &app, &key, &sc, None);

    let res = rt.block_on(client.cancel_order(&guard, &req, None, &ledger, &clock, deadline()?));
    assert_eq!(
        res,
        Err(KisWriteError::LedgerUnavailable {
            reason: "http_transport_error".to_owned(),
        })
    );
    assert!(ledger.snapshot(&key).is_none());

    let captured = server.finish()?;
    assert_eq!(captured.len(), 1);
    assert_eq!(captured.first().map(|r| r.method.as_str()), Some("GET"));
    Ok(())
}

#[test]
fn single_cancel_tcp_drop_then_empty_open_ledger_returns_already_recorded_with_zero_extra_http(
) -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let open_ledger = KrDailyEnvelopeWire::ok(vec![KrDailyRowWire::open(
        "20261122",
        "42",
        "005930",
        "3",
        "1",
        "2",
        Some("00101"),
    )]);
    let empty_ledger = KrDailyEnvelopeWire::ok(Vec::new());
    let server = OrderLoopbackServer::start(vec![
        http_json_reply(200, "OK", &open_ledger, "tr_cont: D\r\n")?,
        Reply::DisconnectBeforeHeaders,
        // Broker already completed cancellation; if a retry issued GET it would get empty rows.
        http_json_reply(200, "OK", &empty_ledger, "tr_cont: D\r\n")?,
    ])?;
    let client = KisOrderClient::new(kis_config(&server.origin, None))?;
    let ledger = InMemoryKisLedger::new();
    let sc = scope(Market::Kr, Mode::Paper);
    let pol = kis_policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let key = kis_intent("005930", OrderSide::Buy, 1);
    let req = cancel_req("42", "005930", "1", Some("20261122"), None)?;
    let orig_fp = kis_cancel_fingerprint(&sc, &key, &req)?;
    let app = cancel_approval(&sc, &key, &req, 1, now)?;
    let guard = make_guard(&pol, &app, &key, &sc, None);

    // First attempt: GET finds open row, POST disconnects -> Dispatched(Unknown).
    let first =
        rt.block_on(client.cancel_order(&guard, &req, None, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        first,
        KisWriteOutcome::Dispatched {
            attempt_id: 1,
            outcome: Observed::Unknown { ref reason },
            record: Some(ref saved),
            ..
        } if reason == "http_transport_error"
            && matches!(saved.state, LedgerState::Unknown { .. })
    ));

    // Retry with identical IntentKey returns AlreadyRecorded (not open_order_not_found), 0 HTTP.
    let retry =
        rt.block_on(client.cancel_order(&guard, &req, None, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        retry,
        KisWriteOutcome::AlreadyRecorded { ref record }
            if record.attempt_id == 1 && matches!(record.state, LedgerState::Unknown { .. })
    ));

    // Same IntentKey + mutated cancel payload returns Conflict before GET, 0 HTTP.
    let changed_req = cancel_req("42", "005930", "2", Some("20261122"), None)?;
    let changed_fp = kis_cancel_fingerprint(&sc, &key, &changed_req)?;
    let changed_app = cancel_approval(&sc, &key, &changed_req, 1, now)?;
    let changed_guard = make_guard(&pol, &changed_app, &key, &sc, None);
    match rt.block_on(client.cancel_order(
        &changed_guard,
        &changed_req,
        None,
        &ledger,
        &clock,
        deadline()?,
    )) {
        Err(KisWriteError::Conflict(detail)) => {
            assert_eq!(detail.intent_key, key);
            assert_eq!(detail.existing_fingerprint, orig_fp);
            assert_eq!(detail.requested_fingerprint, changed_fp);
        }
        other => return Err(format!("expected Conflict, got {other:?}").into()),
    }

    // Ledger load failure before GET returns LedgerUnavailable with 0 GET and 0 POST.
    let key2 = kis_intent("005930", OrderSide::Buy, 2);
    let app2 = cancel_approval(&sc, &key2, &req, 1, now)?;
    let guard2 = make_guard(&pol, &app2, &key2, &sc, None);
    ledger.inject_next_load_failure("ledger_read_timeout");
    assert_eq!(
        rt.block_on(client.cancel_order(&guard2, &req, None, &ledger, &clock, deadline()?)),
        Err(KisWriteError::LedgerUnavailable {
            reason: "ledger_read_timeout".to_owned(),
        })
    );

    let captured = server.finish()?;
    assert_eq!(captured.len(), 2);
    assert_eq!(captured.first().map(|r| r.method.as_str()), Some("GET"));
    assert_eq!(captured.get(1).map(|r| r.method.as_str()), Some("POST"));
    Ok(())
}
