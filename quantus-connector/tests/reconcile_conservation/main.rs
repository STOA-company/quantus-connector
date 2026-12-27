mod fault_tests;
mod ledger;
mod server;

use qb_types::{Observed, Qty};
use quantus_connector::{
    AttemptOutcome, OrderGate, OrderGateConfig, OrderReconciler, ReconcileConfig, ReconcileStatus,
    ReconcileTarget, ReconcileWirePage, SubmitOutcome,
};

use crate::{
    ledger::{
        cancel_event, deadline, fill_event, fixed_clock, instant, make_order, runtime,
        ReconcileTestLedger, TestResult, BASE_UNIX_SECS,
    },
    server::{GetReply, MockBrokerReconcileServer, PostReply},
};

#[test]
fn tcp_drop_order_then_multipage_reconcile_dedup_out_of_order_and_account_isolation() -> TestResult
{
    let (clock, now) = fixed_clock(BASE_UNIX_SECS)?;
    let expires = instant(BASE_UNIX_SECS + 300)?;
    let server = MockBrokerReconcileServer::start(vec![
        PostReply::DropTcpAfterAccept,
        PostReply::Accept("VND-B-001".to_owned()),
    ])?;
    let gate = OrderGate::new(OrderGateConfig::new(server.origin.clone()))?;
    let reconciler = OrderReconciler::new(ReconcileConfig::new(server.origin.clone(), 5))?;
    let ledger = ReconcileTestLedger::new();
    let rt = runtime()?;

    let (req_a, pol_a, app_a) = make_order("acct-A", "10", "50000", "USDT", now, expires)?;
    let (req_b, pol_b, app_b) = make_order("acct-B", "5", "50000", "USDT", now, expires)?;
    let cid_a = req_a.intent_key.client_order_id();

    let sub_a =
        rt.block_on(gate.submit_order(&pol_a, &app_a, &req_a, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        sub_a,
        SubmitOutcome::Dispatched {
            outcome: AttemptOutcome::Unknown { ref reason, .. },
            ..
        } if reason == "http_transport_error"
    ));
    let sub_b =
        rt.block_on(gate.submit_order(&pol_b, &app_b, &req_b, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        sub_b,
        SubmitOutcome::Dispatched {
            outcome: AttemptOutcome::Accepted { ref vendor_id, .. },
            ..
        } if vendor_id == "VND-B-001"
    ));
    let acct_b_before = ledger.snapshot(&req_b.intent_key);

    verify_pass_1_open_dedup(
        &rt,
        &server,
        &reconciler,
        &ledger,
        &clock,
        &req_a.intent_key,
        &cid_a,
    )?;
    assert_eq!(ledger.snapshot(&req_b.intent_key), acct_b_before);

    verify_pass_2_closed(
        &rt,
        &server,
        &reconciler,
        &ledger,
        &clock,
        &req_a.intent_key,
        &cid_a,
    )?;
    assert_eq!(ledger.snapshot(&req_b.intent_key), acct_b_before);

    let resend_a =
        rt.block_on(gate.submit_order(&pol_a, &app_a, &req_a, &ledger, &clock, deadline()?))?;
    assert!(matches!(resend_a, SubmitOutcome::AlreadyRecorded { .. }));

    let stats = server.finish()?;
    assert_eq!(stats.post_writes, 2);
    assert_eq!(
        stats.get_requests,
        vec![
            format!("/api/v1/orders/reconcile?account_id=acct-A&client_order_id={cid_a}"),
            format!(
                "/api/v1/orders/reconcile?account_id=acct-A&client_order_id={cid_a}&cursor=page-2"
            ),
            format!(
                "/api/v1/orders/reconcile?account_id=acct-A&client_order_id={cid_a}&vendor_id=VND-A-001"
            ),
            format!(
                "/api/v1/orders/reconcile?account_id=acct-A&client_order_id={cid_a}&vendor_id=VND-A-001&cursor=close-p2"
            ),
        ]
    );
    Ok(())
}

fn verify_pass_1_open_dedup(
    rt: &tokio::runtime::Runtime,
    server: &MockBrokerReconcileServer,
    reconciler: &OrderReconciler,
    ledger: &ReconcileTestLedger,
    clock: &qb_types::time::FixedClock,
    intent_key: &quantus_connector::IntentKey,
    cid_a: &str,
) -> TestResult {
    server.enqueue_gets(vec![
        GetReply::Page(ReconcileWirePage {
            account_id: "acct-A".to_owned(),
            client_order_id: cid_a.to_owned(),
            vendor_id: "VND-A-001".to_owned(),
            accepted_qty: "10".to_owned(),
            open_remaining: "6".to_owned(),
            events: vec![fill_event("exec-2", "acct-A", cid_a, "VND-A-001", "2.5", 2)],
            end: false,
            next_cursor: Some("page-2".to_owned()),
        }),
        GetReply::Page(ReconcileWirePage {
            account_id: "acct-A".to_owned(),
            client_order_id: cid_a.to_owned(),
            vendor_id: "VND-A-001".to_owned(),
            accepted_qty: "10".to_owned(),
            open_remaining: "6".to_owned(),
            events: vec![
                fill_event("exec-2", "acct-A", cid_a, "VND-A-001", "2.5", 2),
                fill_event("exec-1", "acct-A", cid_a, "VND-A-001", "1.5", 1),
            ],
            end: true,
            next_cursor: None,
        }),
    ])?;

    let target = ReconcileTarget {
        intent_key: intent_key.clone(),
        client_order_id: cid_a.to_owned(),
        vendor_id: None,
    };
    let pass1 = rt.block_on(reconciler.reconcile_order(&target, ledger, clock, deadline()?))?;
    let Observed::Known(snap) = pass1 else {
        return Err(format!("expected Known pass1, got {pass1:?}").into());
    };
    assert_eq!(snap.vendor_id, "VND-A-001");
    assert_eq!(snap.cumulative_filled, Qty::parse("4")?);
    assert_eq!(snap.confirmed_cancelled, Qty::parse("0")?);
    assert_eq!(snap.open_remaining, Qty::parse("6")?);
    assert_eq!(snap.fills.len(), 2);
    assert_eq!(snap.status, ReconcileStatus::Open);
    assert_eq!(snap.pages_fetched, 2);
    Ok(())
}

fn verify_pass_2_closed(
    rt: &tokio::runtime::Runtime,
    server: &MockBrokerReconcileServer,
    reconciler: &OrderReconciler,
    ledger: &ReconcileTestLedger,
    clock: &qb_types::time::FixedClock,
    intent_key: &quantus_connector::IntentKey,
    cid_a: &str,
) -> TestResult {
    server.enqueue_gets(vec![
        GetReply::Page(ReconcileWirePage {
            account_id: "acct-A".to_owned(),
            client_order_id: cid_a.to_owned(),
            vendor_id: "VND-A-001".to_owned(),
            accepted_qty: "10".to_owned(),
            open_remaining: "0".to_owned(),
            events: vec![
                cancel_event("cxl-1", "acct-A", cid_a, "VND-A-001", "3.5", 4),
                fill_event("exec-1", "acct-A", cid_a, "VND-A-001", "1.5", 1),
            ],
            end: false,
            next_cursor: Some("close-p2".to_owned()),
        }),
        GetReply::Page(ReconcileWirePage {
            account_id: "acct-A".to_owned(),
            client_order_id: cid_a.to_owned(),
            vendor_id: "VND-A-001".to_owned(),
            accepted_qty: "10".to_owned(),
            open_remaining: "0".to_owned(),
            events: vec![fill_event("exec-3", "acct-A", cid_a, "VND-A-001", "2.5", 3)],
            end: true,
            next_cursor: None,
        }),
    ])?;

    let target = ReconcileTarget {
        intent_key: intent_key.clone(),
        client_order_id: cid_a.to_owned(),
        vendor_id: Some("VND-A-001".to_owned()),
    };
    let pass2 = rt.block_on(reconciler.reconcile_order(&target, ledger, clock, deadline()?))?;
    let Observed::Known(snap) = pass2 else {
        return Err(format!("expected Known pass2, got {pass2:?}").into());
    };
    assert_eq!(snap.cumulative_filled, Qty::parse("6.5")?);
    assert_eq!(snap.confirmed_cancelled, Qty::parse("3.5")?);
    assert_eq!(snap.open_remaining, Qty::parse("0")?);
    assert_eq!(snap.fills.len(), 3);
    assert_eq!(snap.cancels.len(), 1);
    assert_eq!(snap.status, ReconcileStatus::Closed);
    Ok(())
}

#[test]
fn decimal_exact_fractional_conservation_closes_only_at_zero_remaining() -> TestResult {
    let (clock, now) = fixed_clock(BASE_UNIX_SECS)?;
    let expires = instant(BASE_UNIX_SECS + 300)?;
    let server = MockBrokerReconcileServer::start(vec![PostReply::Accept("VND-DEC-1".to_owned())])?;
    let gate = OrderGate::new(OrderGateConfig::new(server.origin.clone()))?;
    let reconciler = OrderReconciler::new(ReconcileConfig::new(server.origin.clone(), 4))?;
    let ledger = ReconcileTestLedger::new();
    let rt = runtime()?;

    let (req, pol, app) = make_order("acct-dec", "1", "50000", "USDT", now, expires)?;
    let cid = req.intent_key.client_order_id();
    drop(rt.block_on(gate.submit_order(&pol, &app, &req, &ledger, &clock, deadline()?))?);

    server.enqueue_gets(vec![
        GetReply::Page(ReconcileWirePage {
            account_id: "acct-dec".to_owned(),
            client_order_id: cid.clone(),
            vendor_id: "VND-DEC-1".to_owned(),
            accepted_qty: "1.0".to_owned(),
            open_remaining: "0.7".to_owned(),
            events: vec![
                fill_event("exec-d1", "acct-dec", &cid, "VND-DEC-1", "0.1", 1),
                fill_event("exec-d2", "acct-dec", &cid, "VND-DEC-1", "0.2", 2),
            ],
            end: true,
            next_cursor: None,
        }),
        GetReply::Page(ReconcileWirePage {
            account_id: "acct-dec".to_owned(),
            client_order_id: cid.clone(),
            vendor_id: "VND-DEC-1".to_owned(),
            accepted_qty: "1.0".to_owned(),
            open_remaining: "0.0".to_owned(),
            events: vec![cancel_event(
                "cxl-d1",
                "acct-dec",
                &cid,
                "VND-DEC-1",
                "0.7",
                3,
            )],
            end: true,
            next_cursor: None,
        }),
    ])?;

    let target = ReconcileTarget {
        intent_key: req.intent_key.clone(),
        client_order_id: cid,
        vendor_id: Some("VND-DEC-1".to_owned()),
    };
    let open = rt.block_on(reconciler.reconcile_order(&target, &ledger, &clock, deadline()?))?;
    let Observed::Known(open_snap) = open else {
        return Err("expected open snapshot".into());
    };
    assert_eq!(open_snap.cumulative_filled, Qty::parse("0.3")?);
    assert_eq!(open_snap.open_remaining, Qty::parse("0.7")?);
    assert_eq!(open_snap.status, ReconcileStatus::Open);

    let closed = rt.block_on(reconciler.reconcile_order(&target, &ledger, &clock, deadline()?))?;
    let Observed::Known(closed_snap) = closed else {
        return Err("expected closed snapshot".into());
    };
    assert_eq!(closed_snap.cumulative_filled, Qty::parse("0.3")?);
    assert_eq!(closed_snap.confirmed_cancelled, Qty::parse("0.7")?);
    assert_eq!(closed_snap.open_remaining, Qty::parse("0")?);
    assert_eq!(closed_snap.status, ReconcileStatus::Closed);

    let stats = server.finish()?;
    assert_eq!(stats.post_writes, 1);
    assert_eq!(stats.get_requests.len(), 2);
    Ok(())
}
