use qb_types::{Currency, Qty};
use quantus_connector::{
    AttemptOutcome, ClaimDecision, ClaimRequest, LedgerState, Mode, OrderGate, OrderGateConfig,
    OrderLedgerPort, PayloadFingerprint, SubmitOutcome,
};

use crate::{
    broker::{BrokerAction, MockOrderBroker},
    ledger::{
        deadline, fixed_clock, instant, runtime, sample_intent, sample_request, valid_approval,
        valid_policy, FailAfterClock, InMemoryOrderLedger, TestResult, BASE_UNIX_SECS,
    },
};

#[test]
fn post_dispatch_clock_failure_returns_dispatched_unknown_and_preserves_sending() -> TestResult {
    let now = instant(BASE_UNIX_SECS)?;
    let expires = instant(BASE_UNIX_SECS + 300)?;
    let broker =
        MockOrderBroker::start(vec![BrokerAction::DropTcpAfterAccept, BrokerAction::Accept])?;
    let gate = OrderGate::new(OrderGateConfig::new(broker.origin.clone()))?;
    let ledger = InMemoryOrderLedger::new();
    let rt = runtime()?;
    let policy = valid_policy("acct-clock-01", 1, "1000000", expires)?;

    let key1 = sample_intent("acct-clock-01", 1);
    let req1 = sample_request(key1.clone(), "10", "72000", Mode::Paper, "req-clock-drop")?;
    let app1 = valid_approval(&req1, 1, now)?;
    let drop_clock = FailAfterClock::new(now, 1);
    let res1 =
        rt.block_on(gate.submit_order(&policy, &app1, &req1, &ledger, &drop_clock, deadline()?))?;
    assert_eq!(
        res1,
        SubmitOutcome::Dispatched {
            attempt_id: 1,
            client_order_id: key1.client_order_id(),
            outcome: AttemptOutcome::Unknown {
                reason: "post_dispatch_clock_failure:http_transport_error".to_owned(),
                observed_at: now,
            },
            observed_vendor_id: None,
            record: None,
        }
    );
    let saved1 = ledger.snapshot(&key1).ok_or("missing sending record 1")?;
    assert_eq!(saved1.state, LedgerState::Sending);

    let (ok_clock, _) = fixed_clock(BASE_UNIX_SECS)?;
    let retry1 =
        rt.block_on(gate.submit_order(&policy, &app1, &req1, &ledger, &ok_clock, deadline()?))?;
    assert!(matches!(
        retry1,
        SubmitOutcome::AlreadyRecorded { ref record }
            if record.attempt_id == 1 && record.state == LedgerState::Sending
    ));

    let key2 = sample_intent("acct-clock-01", 2);
    let req2 = sample_request(key2.clone(), "6", "72000", Mode::Paper, "req-clock-accept")?;
    let app2 = valid_approval(&req2, 1, now)?;
    let accept_clock = FailAfterClock::new(now, 1);
    let res2 =
        rt.block_on(gate.submit_order(&policy, &app2, &req2, &ledger, &accept_clock, deadline()?))?;
    assert_eq!(
        res2,
        SubmitOutcome::Dispatched {
            attempt_id: 2,
            client_order_id: key2.client_order_id(),
            outcome: AttemptOutcome::Unknown {
                reason: "post_dispatch_clock_failure".to_owned(),
                observed_at: now,
            },
            observed_vendor_id: Some("VND-000002".to_owned()),
            record: None,
        }
    );
    let saved2 = ledger.snapshot(&key2).ok_or("missing sending record 2")?;
    assert_eq!(saved2.state, LedgerState::Sending);

    let stats = broker.finish()?;
    assert_eq!(stats.received_writes, 2);
    assert_eq!(stats.duplicate_writes, 0);
    Ok(())
}

/// Reusable `OrderLedgerPort` conformance harness verifying non-reclaim across every `LedgerState`.
///
/// Any `OrderLedgerPort` implementation must return `AlreadyClaimed` for
/// `Sending`, `Unknown`, `NotSent`, `Accepted`, and `Rejected`, and `Conflict` on a changed
/// payload fingerprint.
pub fn assert_ledger_port_blocks_reclaim_in_all_states<L: OrderLedgerPort>(
    rt: &tokio::runtime::Runtime,
    ledger: &L,
) -> TestResult {
    let now = instant(BASE_UNIX_SECS)?;
    for (leg_seq, transition, expected_state) in ledger_conformance_cases(now)? {
        let key = sample_intent("acct-conform-01", leg_seq);
        let req = sample_request(key.clone(), "10", "72000", Mode::Paper, "req-conform")?;
        let fp = PayloadFingerprint::compute(&req)?;
        let claim = ClaimRequest {
            intent_key: key.clone(),
            fingerprint: fp.clone(),
            client_order_id: key.client_order_id(),
            requested_qty: Qty::parse("10")?,
            order_currency: Currency::new("KRW")?,
            generation: 1,
            claimed_at: now,
        };
        let attempt_id = match rt.block_on(ledger.claim_sending(&claim))? {
            ClaimDecision::Claimed { attempt_id } => attempt_id,
            ClaimDecision::AlreadyClaimed(_)
            | ClaimDecision::Conflict { .. }
            | ClaimDecision::GenerationMismatch { .. } => {
                return Err("expected initial Claimed decision".into());
            }
        };
        if let Some(outcome) = transition {
            drop(rt.block_on(ledger.record_outcome(&key, attempt_id, &outcome))?);
        }
        match rt.block_on(ledger.claim_sending(&claim))? {
            ClaimDecision::AlreadyClaimed(record) => {
                assert_eq!(record.attempt_id, attempt_id);
                assert_eq!(record.state, expected_state);
            }
            ClaimDecision::Claimed { .. }
            | ClaimDecision::Conflict { .. }
            | ClaimDecision::GenerationMismatch { .. } => {
                return Err(format!("state {expected_state:?} must never re-claim").into());
            }
        }
        let mut altered_claim = claim;
        altered_claim.fingerprint = PayloadFingerprint::parse_hex("f".repeat(64))?;
        assert_eq!(
            rt.block_on(ledger.claim_sending(&altered_claim))?,
            ClaimDecision::Conflict {
                existing_fingerprint: fp,
            }
        );
    }
    Ok(())
}

type ConformanceCase = (u32, Option<AttemptOutcome>, LedgerState);

fn ledger_conformance_cases(
    now: qb_types::time::UtcInstant,
) -> Result<Vec<ConformanceCase>, Box<dyn std::error::Error>> {
    Ok(vec![
        (1, None, LedgerState::Sending),
        (
            2,
            Some(AttemptOutcome::Unknown {
                reason: "http_transport_error".to_owned(),
                observed_at: now,
            }),
            LedgerState::Unknown {
                reason: "http_transport_error".to_owned(),
                observed_at: now,
            },
        ),
        (
            3,
            Some(AttemptOutcome::NotSent {
                reason: "invalid_order_target".to_owned(),
                observed_at: now,
            }),
            LedgerState::NotSent {
                reason: "invalid_order_target".to_owned(),
                observed_at: now,
            },
        ),
        (
            4,
            Some(AttemptOutcome::Accepted {
                vendor_id: "VND-CONF-04".to_owned(),
                accepted_qty: Qty::parse("10")?,
                observed_at: now,
            }),
            LedgerState::Accepted {
                vendor_id: "VND-CONF-04".to_owned(),
                accepted_qty: Qty::parse("10")?,
                observed_at: now,
            },
        ),
        (
            5,
            Some(AttemptOutcome::Rejected {
                reason: "insufficient_margin".to_owned(),
                observed_at: now,
            }),
            LedgerState::Rejected {
                reason: "insufficient_margin".to_owned(),
                observed_at: now,
            },
        ),
    ])
}

#[test]
fn in_memory_ledger_port_conformance_blocks_reclaim_in_all_states() -> TestResult {
    let rt = runtime()?;
    let ledger = InMemoryOrderLedger::new();
    assert_ledger_port_blocks_reclaim_in_all_states(&rt, &ledger)
}
