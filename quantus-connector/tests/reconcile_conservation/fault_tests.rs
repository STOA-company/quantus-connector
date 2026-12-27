use qb_types::Observed;
use quantus_connector::{
    OrderGate, OrderGateConfig, OrderReconciler, ReconcileConfig, ReconcileTarget,
    ReconcileWirePage, SubmitOutcome,
};

use crate::{
    ledger::{
        deadline, fill_event, fixed_clock, instant, make_order, runtime, ReconcileTestLedger,
        TestResult, BASE_UNIX_SECS,
    },
    server::{GetReply, MockBrokerReconcileServer, PostReply},
};

#[test]
fn reconcile_faults_preserve_confirmed_fills_and_keep_resends_closed() -> TestResult {
    let (clock, now) = fixed_clock(BASE_UNIX_SECS)?;
    let expires = instant(BASE_UNIX_SECS + 300)?;
    let server = MockBrokerReconcileServer::start(vec![
        PostReply::DropTcpAfterAccept,
        PostReply::Accept("VND-B-ISO".to_owned()),
    ])?;
    let gate = OrderGate::new(OrderGateConfig::new(server.origin.clone()))?;
    let reconciler = OrderReconciler::new(ReconcileConfig::new(server.origin.clone(), 4))?;
    let ledger = ReconcileTestLedger::new();
    let rt = runtime()?;

    let (req_a, pol_a, app_a) = make_order("acct-A", "10", "50000", "USDT", now, expires)?;
    let (req_b, pol_b, app_b) = make_order("acct-B", "10", "50000", "USDT", now, expires)?;
    let cid_a = req_a.intent_key.client_order_id();
    drop(rt.block_on(gate.submit_order(&pol_a, &app_a, &req_a, &ledger, &clock, deadline()?))?);
    drop(rt.block_on(gate.submit_order(&pol_b, &app_b, &req_b, &ledger, &clock, deadline()?))?);
    let acct_b_before = ledger.snapshot(&req_b.intent_key);

    server.enqueue_gets(vec![GetReply::Page(ReconcileWirePage {
        account_id: "acct-A".to_owned(),
        client_order_id: cid_a.clone(),
        vendor_id: "VND-A-FLT".to_owned(),
        accepted_qty: "10".to_owned(),
        open_remaining: "7".to_owned(),
        events: vec![fill_event("exec-1", "acct-A", &cid_a, "VND-A-FLT", "3", 1)],
        end: true,
        next_cursor: None,
    })])?;

    let target = ReconcileTarget {
        intent_key: req_a.intent_key.clone(),
        client_order_id: cid_a.clone(),
        vendor_id: None,
    };
    let baseline =
        rt.block_on(reconciler.reconcile_order(&target, &ledger, &clock, deadline()?))?;
    assert!(matches!(baseline, Observed::Known(_)));
    let confirmed_before = ledger.snapshot(&req_a.intent_key);

    for (replies, expected_reason) in build_fault_batches(&cid_a) {
        server.enqueue_gets(replies)?;
        let observed =
            rt.block_on(reconciler.reconcile_order(&target, &ledger, &clock, deadline()?))?;
        assert_eq!(
            observed,
            Observed::Unknown {
                reason: expected_reason.to_owned(),
            }
        );
        assert_eq!(ledger.snapshot(&req_a.intent_key), confirmed_before);
        assert_eq!(ledger.snapshot(&req_b.intent_key), acct_b_before);
    }

    let retry =
        rt.block_on(gate.submit_order(&pol_a, &app_a, &req_a, &ledger, &clock, deadline()?))?;
    assert!(matches!(retry, SubmitOutcome::AlreadyRecorded { .. }));

    let stats = server.finish()?;
    assert_eq!(stats.post_writes, 2);
    assert_eq!(stats.get_requests.len(), 10);
    Ok(())
}

#[test]
fn unknown_order_rejects_broker_accepted_qty_exceeding_intent() -> TestResult {
    let (clock, now) = fixed_clock(BASE_UNIX_SECS)?;
    let expires = instant(BASE_UNIX_SECS + 300)?;
    let server = MockBrokerReconcileServer::start(vec![PostReply::DropTcpAfterAccept])?;
    let gate = OrderGate::new(OrderGateConfig::new(server.origin.clone()))?;
    let reconciler = OrderReconciler::new(ReconcileConfig::new(server.origin.clone(), 4))?;
    let ledger = ReconcileTestLedger::new();
    let rt = runtime()?;

    let (req, pol, app) = make_order("acct-intent-cap", "10", "50000", "USDT", now, expires)?;
    let cid = req.intent_key.client_order_id();
    drop(rt.block_on(gate.submit_order(&pol, &app, &req, &ledger, &clock, deadline()?))?);

    server.enqueue_gets(vec![GetReply::Page(ReconcileWirePage {
        account_id: "acct-intent-cap".to_owned(),
        client_order_id: cid.clone(),
        vendor_id: "VND-CAP-1".to_owned(),
        accepted_qty: "20".to_owned(),
        open_remaining: "0".to_owned(),
        events: vec![fill_event(
            "exec-over-intent",
            "acct-intent-cap",
            &cid,
            "VND-CAP-1",
            "20",
            1,
        )],
        end: true,
        next_cursor: None,
    })])?;

    let target = ReconcileTarget {
        intent_key: req.intent_key.clone(),
        client_order_id: cid,
        vendor_id: None,
    };
    let observed =
        rt.block_on(reconciler.reconcile_order(&target, &ledger, &clock, deadline()?))?;
    assert_eq!(
        observed,
        Observed::Unknown {
            reason: "reconcile_accepted_qty_exceeds_intent".to_owned(),
        }
    );
    let record = ledger
        .snapshot(&req.intent_key)
        .ok_or("missing ledger record")?;
    assert_eq!(record.reconciled, None);

    let retry = rt.block_on(gate.submit_order(&pol, &app, &req, &ledger, &clock, deadline()?))?;
    assert!(matches!(retry, SubmitOutcome::AlreadyRecorded { .. }));

    let stats = server.finish()?;
    assert_eq!(stats.post_writes, 1);
    assert_eq!(stats.get_requests.len(), 1);
    Ok(())
}

fn page_for(
    cid_a: &str,
    open_remaining: &str,
    events: Vec<quantus_connector::ReconcileWireEvent>,
    end: bool,
    next_cursor: Option<&str>,
) -> GetReply {
    GetReply::Page(ReconcileWirePage {
        account_id: "acct-A".to_owned(),
        client_order_id: cid_a.to_owned(),
        vendor_id: "VND-A-FLT".to_owned(),
        accepted_qty: "10".to_owned(),
        open_remaining: open_remaining.to_owned(),
        events,
        end,
        next_cursor: next_cursor.map(str::to_owned),
    })
}

fn build_fault_batches(cid_a: &str) -> Vec<(Vec<GetReply>, &'static str)> {
    let mut batches = vec![
        (
            vec![page_for(
                cid_a,
                "0",
                vec![fill_event(
                    "exec-over",
                    "acct-A",
                    cid_a,
                    "VND-A-FLT",
                    "8",
                    2,
                )],
                true,
                None,
            )],
            "reconcile_overfill",
        ),
        (
            vec![page_for(cid_a, "-1", Vec::new(), true, None)],
            "reconcile_negative_open_remaining",
        ),
        (
            vec![page_for(
                cid_a,
                "4",
                vec![fill_event("exec-gap", "acct-A", cid_a, "VND-A-FLT", "2", 2)],
                true,
                None,
            )],
            "reconcile_conservation_mismatch",
        ),
        (
            vec![page_for(cid_a, "7", Vec::new(), false, None)],
            "incomplete_page_missing_cursor",
        ),
        (
            vec![
                page_for(
                    cid_a,
                    "5",
                    vec![fill_event("exec-p1", "acct-A", cid_a, "VND-A-FLT", "2", 2)],
                    false,
                    Some("p2-drop"),
                ),
                GetReply::DropTcpBeforeHeaders,
            ],
            "http_transport_error",
        ),
    ];
    batches.extend(build_event_fault_batches(cid_a));
    batches
}

fn build_event_fault_batches(cid_a: &str) -> Vec<(Vec<GetReply>, &'static str)> {
    vec![
        (
            vec![page_for(
                cid_a,
                "5",
                vec![fill_event(
                    "exec-xacct",
                    "acct-B",
                    cid_a,
                    "VND-A-FLT",
                    "2",
                    2,
                )],
                true,
                None,
            )],
            "reconcile_event_account_mismatch",
        ),
        (
            vec![page_for(
                cid_a,
                "6",
                vec![fill_event("exec-1", "acct-A", cid_a, "VND-A-FLT", "4", 1)],
                true,
                None,
            )],
            "reconcile_conflicting_duplicate_execution",
        ),
        (
            vec![page_for(
                cid_a,
                "5",
                vec![quantus_connector::ReconcileWireEvent::Fill {
                    execution_id: "exec-krw".to_owned(),
                    account_id: "acct-A".to_owned(),
                    client_order_id: cid_a.to_owned(),
                    vendor_id: "VND-A-FLT".to_owned(),
                    qty: "2".to_owned(),
                    price: "50000".to_owned(),
                    currency: "KRW".to_owned(),
                    sequence: 2,
                    occurred_at_unix_secs: BASE_UNIX_SECS + 2,
                }],
                true,
                None,
            )],
            "reconcile_fill_currency_mismatch",
        ),
    ]
}
