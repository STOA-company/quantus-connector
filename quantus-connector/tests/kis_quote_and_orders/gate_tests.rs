use qb_types::{Currency, Money, Observed, Price};
use quantus_connector::{
    kis_order_fingerprint, KisOrderClient, KisOrderType, KisWriteError, KisWriteOutcome,
    LedgerState, Market, Mode, OrderSide, PayloadFingerprint, Venue,
};

use crate::{
    ledger::{instant, kis_intent, kis_policy, make_guard, order_approval, InMemoryKisLedger},
    order_tests::make_order,
    server::{
        deadline, fixed_clock, http_json_reply, kis_config, runtime, scope, KisOrderAckEnvelope,
        OrderLoopbackServer, Reply, TestResult, FIXED_UNIX_SECS,
    },
};

#[test]
fn kis_order_tcp_drop_blocks_retry_same_intent_and_payload_conflict() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let server = OrderLoopbackServer::start(vec![Reply::DisconnectBeforeHeaders])?;
    let client = KisOrderClient::new(kis_config(&server.origin, None))?;
    let ledger = InMemoryKisLedger::new();
    let sc = scope(Market::Kr, Mode::Paper);
    let policy = kis_policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let key = kis_intent("005930", OrderSide::Buy, 1);

    let orig_order = make_order(
        "005930",
        OrderSide::Buy,
        KisOrderType::Limit,
        "2",
        Some(("70000", "KRW")),
        None,
    )?;
    let orig_fp = kis_order_fingerprint(&sc, &key, &orig_order, None)?;
    let orig_approval = order_approval(&sc, &key, &orig_order, None, 1, now)?;
    let orig_guard = make_guard(&policy, &orig_approval, &key, &sc, None);

    let first =
        rt.block_on(client.place_order(&orig_guard, &orig_order, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        first,
        KisWriteOutcome::Dispatched {
            attempt_id: 1,
            outcome: Observed::Unknown { ref reason },
            record: Some(ref saved),
            ..
        } if reason == "http_transport_error"
            && saved.attempt_id == 1
            && matches!(saved.state, LedgerState::Unknown { .. })
    ));

    // Retry with identical IntentKey + identical payload -> AlreadyRecorded, 0 extra POSTs.
    let retry =
        rt.block_on(client.place_order(&orig_guard, &orig_order, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        retry,
        KisWriteOutcome::AlreadyRecorded { ref record }
            if record.attempt_id == 1 && matches!(record.state, LedgerState::Unknown { .. })
    ));

    // Same IntentKey + mutated payload (changed qty) -> Conflict, 0 extra POSTs.
    let mutated_order = make_order(
        "005930",
        OrderSide::Buy,
        KisOrderType::Limit,
        "3",
        Some(("70000", "KRW")),
        None,
    )?;
    let mutated_fp = kis_order_fingerprint(&sc, &key, &mutated_order, None)?;
    let mutated_approval = order_approval(&sc, &key, &mutated_order, None, 1, now)?;
    let mutated_guard = make_guard(&policy, &mutated_approval, &key, &sc, None);
    let conflict = rt.block_on(client.place_order(
        &mutated_guard,
        &mutated_order,
        &ledger,
        &clock,
        deadline()?,
    ));
    match conflict {
        Err(KisWriteError::Conflict(detail)) => {
            assert_eq!(detail.intent_key, key);
            assert_eq!(detail.existing_fingerprint, orig_fp);
            assert_eq!(detail.requested_fingerprint, mutated_fp);
        }
        other => return Err(format!("expected Conflict, got {other:?}").into()),
    }

    let captured = server.finish()?;
    assert_eq!(captured.len(), 1);
    assert_eq!(captured.first().map(|r| r.method.as_str()), Some("POST"));
    Ok(())
}

#[test]
fn kis_order_record_outcome_failure_returns_dispatched_and_blocks_retry() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let server = OrderLoopbackServer::start(vec![http_json_reply(
        200,
        "OK",
        &KisOrderAckEnvelope::accepted("8810"),
        "",
    )?])?;
    let client = KisOrderClient::new(kis_config(&server.origin, None))?;
    let ledger = InMemoryKisLedger::new();
    ledger.inject_next_record_failure("disk_full_after_accept");
    let sc = scope(Market::Kr, Mode::Paper);
    let policy = kis_policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let key = kis_intent("005930", OrderSide::Buy, 1);
    let order = make_order(
        "005930",
        OrderSide::Buy,
        KisOrderType::Limit,
        "2",
        Some(("70000", "KRW")),
        None,
    )?;
    let approval = order_approval(&sc, &key, &order, None, 1, now)?;
    let guard = make_guard(&policy, &approval, &key, &sc, None);

    let first = rt.block_on(client.place_order(&guard, &order, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        first,
        KisWriteOutcome::Dispatched {
            attempt_id: 1,
            outcome: Observed::Known(ref rec),
            record: None,
            ..
        } if rec.order_id == "8810"
    ));
    let saved = ledger.snapshot(&key).ok_or("missing sending record")?;
    assert_eq!(saved.state, LedgerState::Sending);

    let retry = rt.block_on(client.place_order(&guard, &order, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        retry,
        KisWriteOutcome::AlreadyRecorded { ref record }
            if record.attempt_id == 1 && record.state == LedgerState::Sending
    ));
    assert_eq!(server.finish()?.len(), 1);
    Ok(())
}

#[test]
fn kis_order_policy_approval_cap_and_ledger_rejections_emit_zero_http() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let server = OrderLoopbackServer::start(Vec::new())?;
    let client = KisOrderClient::new(kis_config(&server.origin, None))?;
    let ledger = InMemoryKisLedger::new();
    ledger.set_account_generation("acct-kis-order-mock", 7);

    let sc = scope(Market::Kr, Mode::Paper);
    let key = kis_intent("005930", OrderSide::Buy, 1);
    let base_policy = kis_policy(Market::Kr, Mode::Paper, 7, "500000")?;
    let limit_order = make_order(
        "005930",
        OrderSide::Buy,
        KisOrderType::Limit,
        "2",
        Some(("70000", "KRW")),
        None,
    )?;
    let limit_approval = order_approval(&sc, &key, &limit_order, None, 7, now)?;

    for (pol, expected_reason) in build_policy_rejections(&base_policy)? {
        let guard = make_guard(&pol, &limit_approval, &key, &sc, None);
        let res =
            rt.block_on(client.place_order(&guard, &limit_order, &ledger, &clock, deadline()?));
        assert_eq!(
            res,
            Err(KisWriteError::PolicyRejected {
                reason: expected_reason.to_owned(),
            })
        );
    }

    assert_market_ref_and_approval_rejections(
        &rt,
        &client,
        &ledger,
        &clock,
        &base_policy,
        &limit_order,
    )?;

    assert!(server.finish()?.is_empty());
    Ok(())
}

fn build_policy_rejections(
    base: &quantus_connector::PolicySnapshot,
) -> Result<Vec<(quantus_connector::PolicySnapshot, &'static str)>, Box<dyn std::error::Error>> {
    let mut wrong_venue = base.clone();
    wrong_venue.venue = Venue::Binance;
    let mut revoked = base.clone();
    revoked.revoked = true;
    let mut dry_run = base.clone();
    dry_run.dry_run = true;
    let mut disallowed = base.clone();
    disallowed.allow_orders = false;
    let mut expired = base.clone();
    expired.expires_at = instant(FIXED_UNIX_SECS)?;
    let mut over_limit = base.clone();
    over_limit.max_notional = Money::parse("100000", Currency::new("KRW")?)?;
    let mut live_policy = base.clone();
    live_policy.mode = Mode::Live;

    Ok(vec![
        (wrong_venue, "policy_venue_mismatch"),
        (revoked, "policy_revoked"),
        (dry_run, "policy_dry_run_active"),
        (disallowed, "policy_orders_disallowed"),
        (expired, "policy_expired"),
        (over_limit, "policy_notional_limit_exceeded"),
        (live_policy, "live_mode_forbidden"),
    ])
}

fn assert_market_ref_and_approval_rejections(
    rt: &tokio::runtime::Runtime,
    client: &KisOrderClient,
    ledger: &InMemoryKisLedger,
    clock: &qb_types::time::FixedClock,
    base_policy: &quantus_connector::PolicySnapshot,
    limit_order: &quantus_connector::KisOrderRequest,
) -> TestResult {
    let sc = scope(Market::Kr, Mode::Paper);
    let key = kis_intent("005930", OrderSide::Buy, 1);
    let limit_approval = order_approval(&sc, &key, limit_order, None, 7, clock.0)?;

    let market_order = make_order(
        "005930",
        OrderSide::Buy,
        KisOrderType::Market,
        "10",
        None,
        None,
    )?;
    let krw = Currency::new("KRW")?;
    let ref_70k = Price::parse("70000", krw.clone())?;
    let zero_ref = Price::parse("0", krw)?;
    let mkt_approval = order_approval(&sc, &key, &market_order, Some(&ref_70k), 7, clock.0)?;
    for (ref_price, expected_reason) in [
        (None, "kis_market_reference_price_required"),
        (Some(&zero_ref), "kis_non_positive_market_reference_price"),
        (Some(&ref_70k), "policy_notional_limit_exceeded"),
    ] {
        let guard = make_guard(base_policy, &mkt_approval, &key, &sc, ref_price);
        let res =
            rt.block_on(client.place_order(&guard, &market_order, ledger, clock, deadline()?));
        assert_eq!(
            res,
            Err(KisWriteError::PolicyRejected {
                reason: expected_reason.to_owned(),
            })
        );
    }

    let mut bad_fp = limit_approval.clone();
    bad_fp.fingerprint = PayloadFingerprint::parse_hex("0".repeat(64))?;
    let bad_fp_guard = make_guard(base_policy, &bad_fp, &key, &sc, None);
    assert_eq!(
        rt.block_on(client.place_order(&bad_fp_guard, limit_order, ledger, clock, deadline()?)),
        Err(KisWriteError::ApprovalRejected {
            reason: "approval_fingerprint_mismatch".to_owned(),
        })
    );

    let mut stale_pol = base_policy.clone();
    stale_pol.generation = 5;
    let stale_app = order_approval(&sc, &key, limit_order, None, 5, clock.0)?;
    let stale_guard = make_guard(&stale_pol, &stale_app, &key, &sc, None);
    assert_eq!(
        rt.block_on(client.place_order(&stale_guard, limit_order, ledger, clock, deadline()?)),
        Err(KisWriteError::PolicyRejected {
            reason: "ledger_generation_mismatch_expected_7_actual_5".to_owned(),
        })
    );

    ledger.inject_next_claim_failure("db_down");
    let ok_guard = make_guard(base_policy, &limit_approval, &key, &sc, None);
    assert_eq!(
        rt.block_on(client.place_order(&ok_guard, limit_order, ledger, clock, deadline()?)),
        Err(KisWriteError::LedgerUnavailable {
            reason: "db_down".to_owned(),
        })
    );
    Ok(())
}

#[test]
fn single_post_order_faults_tcp_drop_5xx_apbk1350_never_retry() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let mid_body_drop = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 90\r\nConnection: close\r\n\r\n{\"rt_cd\":\"0\",\"output\":{\"OD".to_vec();
    let server = OrderLoopbackServer::start(vec![
        Reply::DisconnectBeforeHeaders,
        Reply::Raw(mid_body_drop),
        http_json_reply(
            500,
            "Internal Server Error",
            &KisOrderAckEnvelope::error("1", "EGW00500"),
            "",
        )?,
        http_json_reply(200, "OK", &KisOrderAckEnvelope::error("1", "APBK1350"), "")?,
        http_json_reply(
            200,
            "OK",
            &KisOrderAckEnvelope {
                rt_cd: "0".to_owned(),
                msg_cd: "APBK0013".to_owned(),
                msg1: "ok".to_owned(),
                output: serde_json::json!({}),
            },
            "",
        )?,
    ])?;
    let client = KisOrderClient::new(kis_config(&server.origin, None))?;
    let ledger = InMemoryKisLedger::new();
    let sc = scope(Market::Kr, Mode::Paper);
    let policy = kis_policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let kr_order = make_order(
        "005930",
        OrderSide::Buy,
        KisOrderType::Limit,
        "2",
        Some(("70000", "KRW")),
        None,
    )?;

    for (idx, expected_reason) in [
        "http_transport_error",
        "http_transport_error",
        "kis_http_status_500",
        "kis_transient_APBK1350",
        "kis_order_missing_odno",
    ]
    .iter()
    .enumerate()
    {
        let leg = u32::try_from(idx + 1)?;
        let key = kis_intent("005930", OrderSide::Buy, leg);
        let approval = order_approval(&sc, &key, &kr_order, None, 1, now)?;
        let guard = make_guard(&policy, &approval, &key, &sc, None);
        let res =
            rt.block_on(client.place_order(&guard, &kr_order, &ledger, &clock, deadline()?))?;
        assert!(matches!(
            res,
            KisWriteOutcome::Dispatched {
                outcome: Observed::Unknown { ref reason },
                record: Some(ref saved),
                ..
            } if reason == expected_reason && matches!(saved.state, LedgerState::Unknown { .. })
        ));
    }

    let captured = server.finish()?;
    assert_eq!(captured.len(), 5);
    assert!(captured.iter().all(|r| r.method == "POST"));
    Ok(())
}
