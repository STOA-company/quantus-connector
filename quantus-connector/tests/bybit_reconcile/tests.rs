use qb_types::{Observed, Qty};
use quantus_connector::{
    Broker, BybitNewOrderRequest, BybitOrderDispatchOutcome, BybitOrderSubmitOutcome,
    BybitReconcileTarget, BybitWriteGuard, IntentKey, LedgerState, Mode, OrderSide, Product,
    ReadOnly, ReconcileStatus, Scope,
};
use rust_decimal::Decimal;

use crate::{
    ledger::{
        build_broker, build_order_client, deadline, fixed_clock, intent, order_approval, policy,
        runtime, scope, ReconcileLedger, TestResult,
    },
    server::{json_ok, MockBybitReconcileServer, MockReply},
};

#[test]
fn e2e_submit_tcp_drop_replay_already_recorded_and_two_round_reconcile_closure() -> TestResult {
    let server = MockBybitReconcileServer::start(vec![MockReply::DropTcp])?;
    let client = build_order_client(&server.origin)?;
    let broker = build_broker(&server.origin)?;
    let ledger = ReconcileLedger::new();
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let sc = scope(Product::Linear, Mode::Demo);
    let key = intent(&sc.account_ref, "BTC/USDT:USDT", OrderSide::Buy, 1);
    let link_id = key.client_order_id();
    let req = BybitNewOrderRequest::limit(
        "BTC/USDT:USDT",
        OrderSide::Buy,
        Decimal::from_str_exact("1.5")?,
        Decimal::from_str_exact("60000")?,
    );
    let pol = policy(&sc, "100000", 1)?;
    let appr = order_approval(&sc, &key, &req, 1)?;
    let guard = BybitWriteGuard {
        policy: &pol,
        approval: &appr,
        intent_key: &key,
        scope: &sc,
    };

    let first = rt.block_on(client.submit_order(&guard, &req, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        first,
        BybitOrderSubmitOutcome::Dispatched {
            outcome: BybitOrderDispatchOutcome::Unknown { .. },
            record: Some(ref rec),
            ..
        } if matches!(rec.state, LedgerState::Unknown { .. }) && rec.client_order_id == link_id
    ));
    let retry = rt.block_on(client.submit_order(&guard, &req, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        retry,
        BybitOrderSubmitOutcome::AlreadyRecorded { .. }
    ));

    verify_two_round_reconcile(&server, &broker, &ledger, &sc, &key, &link_id)?;
    let persisted = ledger.snapshot(&key).ok_or("missing ledger record")?;
    assert_eq!(
        persisted.reconciled.as_ref().map(|s| s.status),
        Some(ReconcileStatus::Closed)
    );
    let reqs = server.finish()?;
    assert_eq!(reqs.iter().filter(|r| r.method == "POST").count(), 1);
    assert!(reqs.iter().all(|r| r.sig_valid));
    assert!(reqs
        .iter()
        .any(|r| r.path == "/v5/execution/list" && r.raw_query.contains("cursor=page2")));
    assert!(reqs
        .iter()
        .any(|r| r.method == "POST" && !r.raw_body.is_empty()));
    Ok(())
}

fn verify_two_round_reconcile(
    server: &MockBybitReconcileServer,
    broker: &Broker<ReadOnly>,
    ledger: &ReconcileLedger,
    sc: &Scope,
    key: &IntentKey,
    link_id: &str,
) -> TestResult {
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let target = BybitReconcileTarget::new(key.clone(), "BTC/USDT:USDT");

    server.enqueue(vec![
        json_ok(format!(r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"orderId":"ord-e2e-1","orderLinkId":"{link_id}","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","orderStatus":"PartiallyFilled","qty":"1.5","cumExecQty":"0.6","price":"60000"}}]}}}}"#)),
        json_ok(format!(r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"execId":"e2","orderId":"ord-e2e-1","orderLinkId":"{link_id}","symbol":"BTCUSDT","execQty":"0.4","execPrice":"60000","execTime":"1700000002000"}}],"nextPageCursor":"page2"}}}}"#)),
        json_ok(format!(r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"execId":"e1","orderId":"ord-e2e-1","orderLinkId":"{link_id}","symbol":"BTCUSDT","execQty":"0.2","execPrice":"59950","execTime":"1700000001000"}},{{"execId":"e2","orderId":"ord-e2e-1","orderLinkId":"{link_id}","symbol":"BTCUSDT","execQty":"0.4","execPrice":"60000","execTime":"1700000002000"}}],"nextPageCursor":""}}}}"#)),
    ])?;
    let r1 = rt.block_on(broker.bybit_reconcile_order(sc, &target, ledger, &clock, deadline()?))?;
    match r1 {
        Observed::Known(snap) => {
            assert_eq!(snap.status, ReconcileStatus::Open);
            assert_eq!(snap.accepted_qty, Qty::parse("1.5")?);
            assert_eq!(snap.cumulative_filled, Qty::parse("0.6")?);
            assert_eq!(snap.confirmed_cancelled, Qty::parse("0")?);
            assert_eq!(snap.open_remaining, Qty::parse("0.9")?);
            assert_eq!(snap.fills.len(), 2);
        }
        Observed::Unknown { reason } => return Err(format!("round 1 failed: {reason}").into()),
    }

    server.enqueue(vec![
        json_ok(r#"{"retCode":0,"retMsg":"OK","result":{"list":[]}}"#),
        json_ok(format!(r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"orderId":"ord-e2e-1","orderLinkId":"{link_id}","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","orderStatus":"PartiallyFilledCanceled","qty":"1.5","cumExecQty":"1.0","price":"60000"}}]}}}}"#)),
        json_ok(format!(r#"{{"retCode":0,"retMsg":"OK","result":{{"list":[{{"execId":"e3","orderId":"ord-e2e-1","orderLinkId":"{link_id}","symbol":"BTCUSDT","execQty":"0.4","execPrice":"60010","execTime":"1700000003000"}}],"nextPageCursor":""}}}}"#)),
    ])?;
    let r2 = rt.block_on(broker.bybit_reconcile_order(sc, &target, ledger, &clock, deadline()?))?;
    match r2 {
        Observed::Known(snap) => {
            assert_eq!(snap.status, ReconcileStatus::Closed);
            assert_eq!(snap.accepted_qty, Qty::parse("1.5")?);
            assert_eq!(snap.cumulative_filled, Qty::parse("1")?);
            assert_eq!(snap.confirmed_cancelled, Qty::parse("0.5")?);
            assert_eq!(snap.open_remaining, Qty::parse("0")?);
            assert_eq!(snap.fills.len(), 3);
        }
        Observed::Unknown { reason } => return Err(format!("round 2 failed: {reason}").into()),
    }
    Ok(())
}
