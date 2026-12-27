mod broker;
mod conformance_tests;
mod ledger;
mod policy_tests;

use std::{
    sync::{Arc, Barrier},
    thread,
    time::Duration,
};

use qb_types::time::{Clock, FixedClock, UtcInstant};
use quantus_connector::{
    AttemptOutcome, IntentKey, LedgerState, Mode, OrderGate, OrderGateConfig, OrderGateError,
    PayloadFingerprint, PolicySnapshot, SubmitOutcome,
};

use crate::{
    broker::{BrokerAction, MockOrderBroker},
    ledger::{
        deadline, fixed_clock, instant, pause, runtime, sample_intent, sample_request,
        valid_approval, valid_policy, InMemoryOrderLedger, TestResult, BASE_UNIX_SECS,
    },
};

#[test]
fn post_accept_tcp_drop_records_unknown_and_blocks_retry_restart_and_conflict() -> TestResult {
    let (clock, now) = fixed_clock(BASE_UNIX_SECS)?;
    let expires = instant(BASE_UNIX_SECS + 300)?;
    let broker = MockOrderBroker::start(vec![BrokerAction::DropTcpAfterAccept])?;
    let gate = OrderGate::new(OrderGateConfig::new(broker.origin.clone()))?;
    let ledger = InMemoryOrderLedger::new();
    let rt = runtime()?;

    let key = sample_intent("acct-paper-01", 1);
    let req = sample_request(key.clone(), "10", "72000", Mode::Paper, "req-attempt-1")?;
    let orig_fp = PayloadFingerprint::compute(&req)?;
    let policy = valid_policy("acct-paper-01", 1, "1000000", expires)?;
    let approval = valid_approval(&req, 1, now)?;

    let first =
        rt.block_on(gate.submit_order(&policy, &approval, &req, &ledger, &clock, deadline()?))?;
    assert_first_drop_recorded_unknown(&first, now)?;

    let retry_req = sample_request(key.clone(), "10", "72000", Mode::Paper, "req-retry-2")?;
    let retry = rt.block_on(gate.submit_order(
        &policy,
        &approval,
        &retry_req,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert_already_recorded_unknown(&retry, 1, now)?;

    let restarted_gate = OrderGate::new(OrderGateConfig::new(broker.origin.clone()))?;
    let restart_req = sample_request(key.clone(), "10", "72000", Mode::Paper, "req-restart-3")?;
    let after_restart = rt.block_on(restarted_gate.submit_order(
        &policy,
        &approval,
        &restart_req,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert_already_recorded_unknown(&after_restart, 1, now)?;

    assert_payload_conflicts(
        &rt,
        &restarted_gate,
        &ledger,
        &clock,
        &policy,
        &key,
        &orig_fp,
    )?;

    pause(Duration::from_millis(30));
    let stats = broker.finish()?;
    assert_eq!(stats.received_writes, 1);
    assert_eq!(stats.duplicate_writes, 0);
    assert_eq!(stats.accepted_orders.len(), 1);
    let accepted = stats
        .accepted_orders
        .first()
        .ok_or("missing accepted order")?;
    assert_eq!(accepted.vendor_id, "VND-000001");
    assert_eq!(accepted.client_order_id, key.client_order_id());
    assert_eq!(accepted.accepted_qty, "10");
    assert_eq!(accepted.open_remaining, "10");
    Ok(())
}

fn assert_first_drop_recorded_unknown(outcome: &SubmitOutcome, now: UtcInstant) -> TestResult {
    match outcome {
        SubmitOutcome::Dispatched {
            attempt_id,
            outcome,
            observed_vendor_id,
            record,
            ..
        } => {
            assert_eq!(*attempt_id, 1);
            assert_eq!(*observed_vendor_id, None);
            assert_eq!(
                outcome,
                &AttemptOutcome::Unknown {
                    reason: "http_transport_error".to_owned(),
                    observed_at: now,
                }
            );
            assert!(!matches!(outcome, AttemptOutcome::NotSent { .. }));
            let saved = record.as_ref().ok_or("expected persisted record")?;
            assert_eq!(saved.attempt_id, 1);
            assert_eq!(
                saved.state,
                LedgerState::Unknown {
                    reason: "http_transport_error".to_owned(),
                    observed_at: now,
                }
            );
            Ok(())
        }
        SubmitOutcome::AlreadyRecorded { .. } => Err("expected first dispatch".into()),
    }
}

fn assert_already_recorded_unknown(
    outcome: &SubmitOutcome,
    expected_attempt_id: u64,
    now: UtcInstant,
) -> TestResult {
    match outcome {
        SubmitOutcome::AlreadyRecorded { record } => {
            assert_eq!(record.attempt_id, expected_attempt_id);
            assert_eq!(
                record.state,
                LedgerState::Unknown {
                    reason: "http_transport_error".to_owned(),
                    observed_at: now,
                }
            );
            Ok(())
        }
        SubmitOutcome::Dispatched { .. } => Err("expected AlreadyRecorded".into()),
    }
}

fn check_conflict_error(
    result: Result<SubmitOutcome, OrderGateError>,
    key: &IntentKey,
    orig_fp: &PayloadFingerprint,
    new_fp: &PayloadFingerprint,
) -> TestResult {
    match result {
        Err(OrderGateError::Conflict(detail)) => {
            assert_eq!(&detail.intent_key, key);
            assert_eq!(&detail.existing_fingerprint, orig_fp);
            assert_eq!(&detail.requested_fingerprint, new_fp);
            Ok(())
        }
        Err(
            OrderGateError::InvalidConfig { .. }
            | OrderGateError::InvalidRequest { .. }
            | OrderGateError::PolicyRejected { .. }
            | OrderGateError::ApprovalRejected { .. }
            | OrderGateError::LedgerUnavailable { .. }
            | OrderGateError::ClockFailure,
        )
        | Ok(_) => Err("expected OrderGateError::Conflict".into()),
    }
}

fn assert_payload_conflicts(
    rt: &tokio::runtime::Runtime,
    gate: &OrderGate,
    ledger: &InMemoryOrderLedger,
    clock: &FixedClock,
    policy: &PolicySnapshot,
    key: &IntentKey,
    orig_fp: &PayloadFingerprint,
) -> TestResult {
    let now = clock.now()?;
    let price_req = sample_request(
        key.clone(),
        "10",
        "72500",
        Mode::Paper,
        "req-conflict-price",
    )?;
    let price_fp = PayloadFingerprint::compute(&price_req)?;
    let price_app = valid_approval(&price_req, 1, now)?;
    let price_res =
        rt.block_on(gate.submit_order(policy, &price_app, &price_req, ledger, clock, deadline()?));
    check_conflict_error(price_res, key, orig_fp, &price_fp)?;

    let qty_req = sample_request(key.clone(), "12", "72000", Mode::Paper, "req-conflict-qty")?;
    let qty_fp = PayloadFingerprint::compute(&qty_req)?;
    let qty_app = valid_approval(&qty_req, 1, now)?;
    let qty_res =
        rt.block_on(gate.submit_order(policy, &qty_app, &qty_req, ledger, clock, deadline()?));
    check_conflict_error(qty_res, key, orig_fp, &qty_fp)
}

#[test]
fn concurrent_race_same_intent_key_with_tcp_drop_writes_once() -> TestResult {
    let (clock, now) = fixed_clock(BASE_UNIX_SECS)?;
    let expires = instant(BASE_UNIX_SECS + 300)?;
    let broker = MockOrderBroker::start(vec![BrokerAction::DropTcpAfterAccept])?;
    let ledger = Arc::new(InMemoryOrderLedger::new());
    let barrier = Arc::new(Barrier::new(2));
    let key = sample_intent("acct-race-01", 1);
    let policy = valid_policy("acct-race-01", 1, "1000000", expires)?;

    let mut handles = Vec::new();
    for idx in 0..2 {
        let origin = broker.origin.clone();
        let ledger_ref = Arc::clone(&ledger);
        let barrier_ref = Arc::clone(&barrier);
        let key_clone = key.clone();
        let policy_clone = policy.clone();
        handles.push(thread::spawn(move || -> Result<SubmitOutcome, String> {
            let req = sample_request(
                key_clone,
                "10",
                "72000",
                Mode::Paper,
                &format!("req-race-{idx}"),
            )
            .map_err(|e| e.to_string())?;
            let approval = valid_approval(&req, 1, now).map_err(|e| e.to_string())?;
            let gate = OrderGate::new(OrderGateConfig::new(origin)).map_err(|e| e.to_string())?;
            let rt = runtime().map_err(|e| e.to_string())?;
            let budget = deadline().map_err(str::to_owned)?;
            barrier_ref.wait();
            rt.block_on(gate.submit_order(
                &policy_clone,
                &approval,
                &req,
                ledger_ref.as_ref(),
                &clock,
                budget,
            ))
            .map_err(|e| e.to_string())
        }));
    }

    let mut dispatched = 0usize;
    let mut already_recorded = 0usize;
    for handle in handles {
        let outcome = handle.join().map_err(|_| "worker thread panicked")??;
        match outcome {
            SubmitOutcome::Dispatched { outcome, .. } => {
                assert_eq!(
                    outcome,
                    AttemptOutcome::Unknown {
                        reason: "http_transport_error".to_owned(),
                        observed_at: now,
                    }
                );
                dispatched += 1;
            }
            SubmitOutcome::AlreadyRecorded { record } => {
                assert_eq!(record.attempt_id, 1);
                assert!(matches!(
                    record.state,
                    LedgerState::Sending | LedgerState::Unknown { .. }
                ));
                already_recorded += 1;
            }
        }
    }

    assert_eq!(dispatched, 1);
    assert_eq!(already_recorded, 1);
    let stats = broker.finish()?;
    assert_eq!(stats.received_writes, 1);
    assert_eq!(stats.duplicate_writes, 0);
    Ok(())
}

#[test]
fn accepted_rejected_and_record_outcome_failure_preserve_single_write() -> TestResult {
    let (clock, now) = fixed_clock(BASE_UNIX_SECS)?;
    let expires = instant(BASE_UNIX_SECS + 300)?;
    let broker = MockOrderBroker::start(vec![
        BrokerAction::Accept,
        BrokerAction::Reject {
            status: 422,
            reason: "insufficient_buying_power".to_owned(),
        },
        BrokerAction::Accept,
    ])?;
    let gate = OrderGate::new(OrderGateConfig::new(broker.origin.clone()))?;
    let ledger = InMemoryOrderLedger::new();
    let rt = runtime()?;
    let policy = valid_policy("acct-paper-01", 1, "1000000", expires)?;

    let req1 = sample_request(
        sample_intent("acct-paper-01", 1),
        "10",
        "72000",
        Mode::Paper,
        "req-1",
    )?;
    let app1 = valid_approval(&req1, 1, now)?;
    let res1 =
        rt.block_on(gate.submit_order(&policy, &app1, &req1, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        res1,
        SubmitOutcome::Dispatched {
            outcome: AttemptOutcome::Accepted { ref vendor_id, .. },
            observed_vendor_id: Some(ref observed_id),
            ..
        } if vendor_id == "VND-000001" && observed_id == "VND-000001"
    ));

    let req2 = sample_request(
        sample_intent("acct-paper-01", 2),
        "5",
        "72000",
        Mode::Paper,
        "req-2",
    )?;
    let app2 = valid_approval(&req2, 1, now)?;
    let res2 =
        rt.block_on(gate.submit_order(&policy, &app2, &req2, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        res2,
        SubmitOutcome::Dispatched {
            outcome: AttemptOutcome::Rejected { ref reason, .. },
            observed_vendor_id: None,
            ..
        } if reason == "insufficient_buying_power"
    ));

    assert_record_outcome_failure_preserves_vendor_id(&rt, &gate, &ledger, &clock, &policy, now)?;

    let stats = broker.finish()?;
    assert_eq!(stats.received_writes, 3);
    assert_eq!(stats.duplicate_writes, 0);
    assert_eq!(stats.captured_requests.len(), 3);
    let first_headers = stats.captured_headers.first().ok_or("missing headers")?;
    assert!(first_headers
        .iter()
        .any(|(k, v)| k == "idempotency-key" && v == &req1.intent_key.client_order_id()));
    Ok(())
}

fn assert_record_outcome_failure_preserves_vendor_id(
    rt: &tokio::runtime::Runtime,
    gate: &OrderGate,
    ledger: &InMemoryOrderLedger,
    clock: &FixedClock,
    policy: &PolicySnapshot,
    now: UtcInstant,
) -> TestResult {
    let key3 = sample_intent("acct-paper-01", 3);
    let req3 = sample_request(key3.clone(), "4", "72000", Mode::Paper, "req-3")?;
    let app3 = valid_approval(&req3, 1, now)?;
    ledger.inject_next_record_failure("disk_full_after_accept");
    let res3 = rt.block_on(gate.submit_order(policy, &app3, &req3, ledger, clock, deadline()?))?;
    assert!(matches!(
        res3,
        SubmitOutcome::Dispatched {
            outcome: AttemptOutcome::Unknown { ref reason, .. },
            observed_vendor_id: Some(ref observed_id),
            record: None,
            ..
        } if reason == "ledger_record_outcome_failed:disk_full_after_accept"
            && observed_id == "VND-000003"
    ));
    let saved3 = ledger.snapshot(&key3).ok_or("missing sending record")?;
    assert_eq!(saved3.state, LedgerState::Sending);

    let retry3 =
        rt.block_on(gate.submit_order(policy, &app3, &req3, ledger, clock, deadline()?))?;
    assert!(matches!(
        retry3,
        SubmitOutcome::AlreadyRecorded { ref record }
            if record.attempt_id == 3 && record.state == LedgerState::Sending
    ));
    Ok(())
}
