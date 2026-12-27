use qb_types::Observed;
use quantus_connector::{
    grvt_client_order_id, GrvtOrderDispatchOutcome, GrvtOrderPorts, GrvtOrderSubmitOutcome,
    GrvtReconcileTarget, GrvtWriteGuard, LedgerState, ReconcileStatus,
};
use serde_json::json;

use crate::{
    server::{MockGrvtServer, ServerReply},
    support::{
        clock, deadline, demo_scope, order_client, read_broker, runtime, sample_approval,
        sample_intent, sample_limit_order, sample_policy, ActiveLinkStore, ReconcileLedger,
        StaticSigner, TestResult, FIXED_UNIX_SECS, SUB_ACCOUNT_ID,
    },
};

pub fn order_json(oid: &str, cid: &str, status: &str, size: &str, traded: &str) -> String {
    json!({
        "result": {
            "order_id": oid,
            "is_market": false,
            "metadata": {"client_order_id": cid},
            "legs": [{
                "instrument": "BTC_USDT_Perp",
                "size": size,
                "limit_price": "70000",
                "is_buying_asset": true
            }],
            "state": {
                "status": status,
                "traded_size": [traded],
                "avg_fill_price": ["70000"]
            }
        }
    })
    .to_string()
}

pub fn fill_row(
    ev: &str,
    oid: &str,
    cid: &str,
    size: &str,
    price: &str,
    ts_ns: &str,
) -> serde_json::Value {
    json!({
        "event_id": ev,
        "sub_account_id": SUB_ACCOUNT_ID,
        "instrument": "BTC_USDT_Perp",
        "order_id": oid,
        "client_order_id": cid,
        "size": size,
        "price": price,
        "event_time": ts_ns
    })
}

fn e2e_server_replies(cid: &str) -> Vec<ServerReply> {
    let t1 = format!("{}100000000", FIXED_UNIX_SECS);
    let t2 = format!("{}200000000", FIXED_UNIX_SECS);
    let t3 = format!("{}300000000", FIXED_UNIX_SECS);
    vec![
        ServerReply::login_ok(),
        ServerReply::DropTcp,
        ServerReply::login_ok(),
        ServerReply::json(200, order_json("oid-e2e-1", cid, "OPEN", "1.0", "0.4")),
        ServerReply::json(
            200,
            json!({
                "result": [
                    fill_row("ev-2", "oid-e2e-1", cid, "0.25", "70000", &t2),
                    fill_row("ev-1", "oid-e2e-1", cid, "0.15", "69950", &t1)
                ],
                "next": "cursor-p2"
            })
            .to_string(),
        ),
        ServerReply::json(
            200,
            json!({
                "result": [fill_row("ev-1", "oid-e2e-1", cid, "0.15", "69950", &t1)],
                "next": ""
            })
            .to_string(),
        ),
        ServerReply::json(200, order_json("oid-e2e-1", cid, "FILLED", "1.0", "1.0")),
        ServerReply::json(
            200,
            json!({
                "result": [
                    fill_row("ev-1", "oid-e2e-1", cid, "0.15", "69950", &t1),
                    fill_row("ev-2", "oid-e2e-1", cid, "0.25", "70000", &t2),
                    fill_row("ev-3", "oid-e2e-1", cid, "0.6", "70010", &t3)
                ],
                "next": ""
            })
            .to_string(),
        ),
    ]
}

#[test]
fn e2e_tcp_drop_then_retry_dedup_then_multipage_reconcile_conservation() -> TestResult {
    let intent = sample_intent();
    let cid = grvt_client_order_id(&intent.client_order_id());
    let server = MockGrvtServer::start(e2e_server_replies(&cid))?;
    let scope = demo_scope();
    let req = sample_limit_order()?;
    let policy = sample_policy(&scope)?;
    let approval = sample_approval(&scope, &intent, &req)?;
    let guard = GrvtWriteGuard {
        policy: &policy,
        approval: &approval,
        intent_key: &intent,
        scope: &scope,
    };
    let ledger = ReconcileLedger::new();
    let links = ActiveLinkStore::new()?;
    let ports = GrvtOrderPorts {
        ledger: &ledger,
        links: &links,
        signer: &StaticSigner,
    };
    let client = order_client(&server.origin)?;
    let broker = read_broker(&server.origin, 10)?;
    let rt = runtime()?;
    let clk = clock()?;

    let first = rt.block_on(client.submit_order(&guard, &req, &ports, &clk, deadline()?))?;
    assert!(matches!(
        first,
        GrvtOrderSubmitOutcome::Dispatched {
            outcome: GrvtOrderDispatchOutcome::Unknown { .. },
            ..
        }
    ));
    assert!(matches!(
        ledger.record(&intent).map(|r| r.state),
        Some(LedgerState::Unknown { .. })
    ));
    let retry = rt.block_on(client.submit_order(&guard, &req, &ports, &clk, deadline()?))?;
    assert!(matches!(
        retry,
        GrvtOrderSubmitOutcome::AlreadyRecorded { .. }
    ));

    let target = GrvtReconcileTarget::new(intent.clone(), "BTC_USDT_Perp");
    let Observed::Known(snap1) =
        rt.block_on(broker.grvt_reconcile_order(&scope, &target, &ledger, &clk, deadline()?))?
    else {
        return Err("expected Known reconcile turn 1".into());
    };
    assert_eq!(snap1.status, ReconcileStatus::Open);
    assert_eq!(snap1.cumulative_filled.value(), "0.4");
    assert_eq!(snap1.open_remaining.value(), "0.6");
    assert_eq!(snap1.fills.len(), 2);
    assert!(snap1.fills.contains_key("ev-1"));
    assert!(snap1.fills.contains_key("ev-2"));

    let Observed::Known(snap2) =
        rt.block_on(broker.grvt_reconcile_order(&scope, &target, &ledger, &clk, deadline()?))?
    else {
        return Err("expected Known reconcile turn 2".into());
    };
    assert_eq!(snap2.status, ReconcileStatus::Closed);
    assert_eq!(snap2.accepted_qty.value(), "1");
    assert_eq!(snap2.cumulative_filled.value(), "1");
    assert_eq!(snap2.confirmed_cancelled.value(), "0");
    assert_eq!(snap2.open_remaining.value(), "0");
    assert_eq!(snap2.fills.len(), 3);
    assert_eq!(
        ledger.record(&intent).and_then(|r| r.reconciled),
        Some(snap2)
    );
    let create_posts = server
        .finish()?
        .iter()
        .filter(|r| r.path == "/full/v1/create_order")
        .count();
    assert_eq!(create_posts, 1);
    Ok(())
}

pub fn seed_submitted_intent(
    rt: &tokio::runtime::Runtime,
    origin: &str,
    ledger: &ReconcileLedger,
) -> Result<String, Box<dyn std::error::Error>> {
    let scope = demo_scope();
    let intent = sample_intent();
    let req = sample_limit_order()?;
    let policy = sample_policy(&scope)?;
    let approval = sample_approval(&scope, &intent, &req)?;
    let guard = GrvtWriteGuard {
        policy: &policy,
        approval: &approval,
        intent_key: &intent,
        scope: &scope,
    };
    let links = ActiveLinkStore::new()?;
    let ports = GrvtOrderPorts {
        ledger,
        links: &links,
        signer: &StaticSigner,
    };
    let client = order_client(origin)?;
    let clk = clock()?;
    drop(rt.block_on(client.submit_order(&guard, &req, &ports, &clk, deadline()?))?);
    Ok(grvt_client_order_id(&intent.client_order_id()))
}

#[test]
fn reconcile_cancelled_partial_fill_and_save_failure_preserves_prior_snapshot() -> TestResult {
    let intent = sample_intent();
    let cid = grvt_client_order_id(&intent.client_order_id());
    let t1 = format!("{}100000000", FIXED_UNIX_SECS);
    let server = MockGrvtServer::start(vec![
        ServerReply::login_ok(),
        ServerReply::DropTcp,
        ServerReply::login_ok(),
        ServerReply::json(200, order_json("oid-c1", &cid, "CANCELLED", "1.0", "0.4")),
        ServerReply::json(
            200,
            json!({"result": [fill_row("ev-c1", "oid-c1", &cid, "0.4", "70000", &t1)], "next": ""})
                .to_string(),
        ),
        ServerReply::json(200, order_json("oid-c1", &cid, "CANCELLED", "1.0", "0.4")),
        ServerReply::json(
            200,
            json!({"result": [fill_row("ev-c1", "oid-c1", &cid, "0.4", "70000", &t1)], "next": ""})
                .to_string(),
        ),
    ])?;
    let rt = runtime()?;
    let ledger = ReconcileLedger::new();
    drop(seed_submitted_intent(&rt, &server.origin, &ledger)?);
    let broker = read_broker(&server.origin, 10)?;
    let scope = demo_scope();
    let clk = clock()?;
    let target = GrvtReconcileTarget::new(intent.clone(), "BTC_USDT_Perp");

    let first =
        rt.block_on(broker.grvt_reconcile_order(&scope, &target, &ledger, &clk, deadline()?))?;
    let Observed::Known(snap) = first else {
        return Err("expected Known cancelled partial fill".into());
    };
    assert_eq!(snap.status, ReconcileStatus::Closed);
    assert_eq!(snap.cumulative_filled.value(), "0.4");
    assert_eq!(snap.confirmed_cancelled.value(), "0.6");
    assert_eq!(snap.open_remaining.value(), "0");

    ledger.fail_next_save_reconcile("ledger_disk_full");
    let second =
        rt.block_on(broker.grvt_reconcile_order(&scope, &target, &ledger, &clk, deadline()?))?;
    assert!(matches!(second, Observed::Unknown { .. }));
    assert_eq!(
        ledger.record(&intent).and_then(|r| r.reconciled),
        Some(snap)
    );
    drop(server.finish()?);
    Ok(())
}

#[test]
fn reconcile_faults_cursor_cycle_max_pages_conflicting_fill_and_over_qty() -> TestResult {
    let intent = sample_intent();
    let cid = grvt_client_order_id(&intent.client_order_id());
    let t1 = format!("{}100000000", FIXED_UNIX_SECS);
    let server = MockGrvtServer::start(vec![
        ServerReply::login_ok(),
        ServerReply::DropTcp,
        ServerReply::login_ok(),
        ServerReply::json(200, order_json("oid-f1", &cid, "OPEN", "1.0", "0.2")),
        ServerReply::json(200, json!({"result": [], "next": "c1"}).to_string()),
        ServerReply::json(200, json!({"result": [], "next": "c1"}).to_string()),
        ServerReply::json(200, order_json("oid-f1", &cid, "OPEN", "1.0", "0.2")),
        ServerReply::json(
            200,
            json!({
                "result": [
                    fill_row("ev-dup", "oid-f1", &cid, "0.2", "70000", &t1),
                    fill_row("ev-dup", "oid-f1", &cid, "0.2", "70005", &t1)
                ],
                "next": ""
            })
            .to_string(),
        ),
        ServerReply::json(200, order_json("oid-f1", &cid, "OPEN", "1.0", "0.2")),
        ServerReply::json(
            200,
            json!({"result": [fill_row("ev-bad", "oid-OTHER", &cid, "0.2", "70000", &t1)], "next": ""})
                .to_string(),
        ),
        ServerReply::json(200, order_json("oid-f1", &cid, "OPEN", "1.5", "0.2")),
        ServerReply::json(
            200,
            json!({"result": [fill_row("ev-1", "oid-f1", &cid, "0.2", "70000", &t1)], "next": ""})
                .to_string(),
        ),
        ServerReply::json(200, order_json("oid-f1", &cid, "OPEN", "1.0", "0.2")),
        ServerReply::json(200, json!({"result": [], "next": "c-a"}).to_string()),
        ServerReply::json(200, json!({"result": [], "next": "c-b"}).to_string()),
        ServerReply::json(200, json!({"result": [], "next": "c-c"}).to_string()),
    ])?;
    let rt = runtime()?;
    let ledger = ReconcileLedger::new();
    drop(seed_submitted_intent(&rt, &server.origin, &ledger)?);
    let broker = read_broker(&server.origin, 2)?;
    let scope = demo_scope();
    let clk = clock()?;
    let target = GrvtReconcileTarget::new(intent.clone(), "BTC_USDT_Perp");

    for _ in 0..5 {
        let obs =
            rt.block_on(broker.grvt_reconcile_order(&scope, &target, &ledger, &clk, deadline()?))?;
        assert!(matches!(obs, Observed::Unknown { .. }));
    }
    assert!(ledger.record(&intent).and_then(|r| r.reconciled).is_none());
    drop(server.finish()?);
    Ok(())
}
