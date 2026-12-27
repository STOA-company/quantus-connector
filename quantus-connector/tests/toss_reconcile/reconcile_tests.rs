use qb_types::Observed;
use quantus_connector::{
    LedgerState, Market, OrderSide, ReconcileStatus, TossNewOrderRequest, TossOrderDispatchOutcome,
    TossOrderSubmitOutcome, TossReconcileTarget, TossWriteGuard,
};
use rust_decimal::Decimal;

use crate::{
    ledger::{
        approval, build_broker_and_client, deadline, in_session_clock, intent, policy, runtime,
        scope, TestLedger, TestResult,
    },
    server::{json_ok, MockReply, MockTossReconcileServer},
};

#[test]
fn e2e_submit_tcp_drop_already_recorded_and_reconcile_partial_to_cancelled() -> TestResult {
    let sc = scope(Market::Kr);
    let key = intent(&sc.account_ref, "005930", OrderSide::Buy, 1);
    let cid = key.client_order_id();
    let partial_resp = format!(
        r#"{{"result":{{"hasNext":false,"orders":[{{"orderId":"ord-e2e-1","clientOrderId":"{cid}","symbol":"005930","quantity":"5","execution":{{"filledQuantity":"2"}},"status":"PARTIAL_FILLED"}}]}}}}"#
    );
    let cancelled_resp = format!(
        r#"{{"result":{{"hasNext":false,"orders":[{{"orderId":"ord-e2e-1","clientOrderId":"{cid}","symbol":"005930","quantity":"5","execution":{{"filledQuantity":"2","cancelledQuantity":"3"}},"status":"CANCELLED"}}]}}}}"#
    );
    let server = MockTossReconcileServer::start(vec![
        MockReply::DropTcp,
        json_ok(partial_resp),
        json_ok(cancelled_resp),
    ])?;
    let (broker, client) = build_broker_and_client(&server.origin)?;
    let ledger = TestLedger::new();
    let clock = in_session_clock()?;
    let rt = runtime()?;
    let pol = policy(&sc, "500000", "KRW", clock.0)?;
    let req = TossNewOrderRequest::limit("005930", OrderSide::Buy, 5, Decimal::from(70_000));
    let appr = approval(&sc, &key, &req, clock.0)?;
    let guard = TossWriteGuard {
        policy: &pol,
        approval: &appr,
        intent_key: &key,
        scope: &sc,
    };

    let first = rt.block_on(client.submit_order(&guard, &req, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        first,
        TossOrderSubmitOutcome::Dispatched {
            outcome: TossOrderDispatchOutcome::Unknown { .. },
            record: Some(ref rec),
            ..
        } if matches!(rec.state, LedgerState::Unknown { .. })
    ));
    let retry = rt.block_on(client.submit_order(&guard, &req, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        retry,
        TossOrderSubmitOutcome::AlreadyRecorded { .. }
    ));

    let target = TossReconcileTarget::new(key.clone(), "005930");
    let rec1 =
        rt.block_on(broker.toss_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        rec1,
        Observed::Known(ref s)
            if s.vendor_id == "ord-e2e-1" && s.accepted_qty.value() == "5"
            && s.cumulative_filled.value() == "2" && s.open_remaining.value() == "3"
            && s.status == ReconcileStatus::Open
    ));
    let rec2 =
        rt.block_on(broker.toss_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        rec2,
        Observed::Known(ref s)
            if s.cumulative_filled.value() == "2" && s.confirmed_cancelled.value() == "3"
            && s.open_remaining.value() == "0" && s.status == ReconcileStatus::Closed
            && s.cancels.contains_key("toss-cancel-ord-e2e-1")
    ));
    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs.first().map(|r| r.method.as_str()), Some("POST"));
    assert_eq!(
        reqs.get(1)
            .map(|r| (r.method.as_str(), r.path.as_str(), r.raw_query.as_str())),
        Some(("GET", "/api/v1/orders", "symbol=005930"))
    );
    Ok(())
}

#[test]
fn reconcile_rejects_has_next_overfill_mismatch_and_save_failure() -> TestResult {
    let sc = scope(Market::Kr);
    let key = intent(&sc.account_ref, "005930", OrderSide::Buy, 10);
    let cid = key.client_order_id();
    let server = MockTossReconcileServer::start(vec![
        json_ok(r#"{"result":{"orderId":"o10"}}"#),
        json_ok(format!(
            r#"{{"result":{{"hasNext":true,"orders":[{{"orderId":"o10","clientOrderId":"{cid}","symbol":"005930","quantity":"2","execution":{{"filledQuantity":"2"}},"status":"FILLED"}}]}}}}"#
        )),
        json_ok(format!(
            r#"{{"result":{{"hasNext":false,"orders":[{{"orderId":"o10","clientOrderId":"{cid}","symbol":"005930","quantity":"9","execution":{{"filledQuantity":"2"}},"status":"PARTIAL_FILLED"}}]}}}}"#
        )),
        json_ok(format!(
            r#"{{"result":{{"hasNext":false,"orders":[{{"orderId":"o10","clientOrderId":"{cid}","symbol":"005930","quantity":"2","execution":{{"filledQuantity":"3"}},"status":"FILLED"}}]}}}}"#
        )),
        json_ok(format!(
            r#"{{"result":{{"hasNext":false,"orders":[{{"orderId":"o10","clientOrderId":"{cid}","symbol":"005930","quantity":"2","execution":{{"filledQuantity":"2"}},"status":"FILLED"}}]}}}}"#
        )),
    ])?;
    let (broker, client) = build_broker_and_client(&server.origin)?;
    let ledger = TestLedger::new();
    let clock = in_session_clock()?;
    let rt = runtime()?;
    let pol = policy(&sc, "500000", "KRW", clock.0)?;
    let req = TossNewOrderRequest::limit("005930", OrderSide::Buy, 2, Decimal::from(70_000));
    let appr = approval(&sc, &key, &req, clock.0)?;
    let guard = TossWriteGuard {
        policy: &pol,
        approval: &appr,
        intent_key: &key,
        scope: &sc,
    };
    drop(rt.block_on(client.submit_order(&guard, &req, &ledger, &clock, deadline()?))?);

    let mut wrong_acct = sc.clone();
    wrong_acct.account_ref = "other-acct".to_owned();
    let target = TossReconcileTarget::new(key.clone(), "005930").with_order_id("o10");
    assert!(matches!(
        rt.block_on(broker.toss_reconcile_order(&wrong_acct, &target, &ledger, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "toss_reconcile_account_mismatch"
    ));
    let wrong_oid = TossReconcileTarget::new(key.clone(), "005930").with_order_id("wrong-id");
    assert!(matches!(
        rt.block_on(broker.toss_reconcile_order(&sc, &wrong_oid, &ledger, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "toss_reconcile_order_id_mismatch"
    ));
    assert!(matches!(
        rt.block_on(broker.toss_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "toss_orders_pagination_unverified"
    ));
    assert!(matches!(
        rt.block_on(broker.toss_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "toss_reconcile_quantity_exceeds_requested"
    ));
    assert!(matches!(
        rt.block_on(broker.toss_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "toss_reconcile_overfill"
    ));
    ledger.inject_next_save_reconcile_failure("db_readonly");
    assert!(matches!(
        rt.block_on(broker.toss_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason.contains("db_readonly")
    ));
    assert!(ledger.snapshot(&key).and_then(|r| r.reconciled).is_none());
    assert_eq!(server.finish()?.len(), 5);
    Ok(())
}

#[test]
fn reconcile_keeps_us_amount_market_buy_safely_unknown() -> TestResult {
    let us_sc = scope(Market::Us);
    let us_key = intent(&us_sc.account_ref, "AAPL", OrderSide::Buy, 11);
    let us_cid = us_key.client_order_id();
    let amount_resp = format!(
        r#"{{"result":{{"hasNext":false,"orders":[{{"orderId":"o11","clientOrderId":"{us_cid}","symbol":"AAPL","orderAmount":"57.12","execution":{{"filledQuantity":"0.300631"}},"status":"FILLED"}}]}}}}"#
    );
    let server = MockTossReconcileServer::start(vec![
        json_ok(r#"{"result":{"orderId":"o11"}}"#),
        json_ok(amount_resp),
    ])?;
    let (broker, client) = build_broker_and_client(&server.origin)?;
    let ledger = TestLedger::new();
    let clock = in_session_clock()?;
    let rt = runtime()?;

    let us_pol = policy(&us_sc, "500", "USD", clock.0)?;
    let us_req = TossNewOrderRequest::amount_market_buy("AAPL", Decimal::from_str_exact("57.12")?);
    let us_appr = approval(&us_sc, &us_key, &us_req, clock.0)?;
    let us_guard = TossWriteGuard {
        policy: &us_pol,
        approval: &us_appr,
        intent_key: &us_key,
        scope: &us_sc,
    };
    drop(rt.block_on(client.submit_order(&us_guard, &us_req, &ledger, &clock, deadline()?))?);

    let us_target = TossReconcileTarget::new(us_key.clone(), "AAPL").with_order_id("o11");
    assert!(matches!(
        rt.block_on(broker.toss_reconcile_order(&us_sc, &us_target, &ledger, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "toss_reconcile_amount_order_qty_unverified"
    ));
    assert!(ledger
        .snapshot(&us_key)
        .and_then(|r| r.reconciled)
        .is_none());
    assert_eq!(server.finish()?.len(), 2);
    Ok(())
}

#[test]
fn reconcile_rejects_regressing_cumulative_filled_as_unknown() -> TestResult {
    let sc = scope(Market::Kr);
    let key = intent(&sc.account_ref, "005930", OrderSide::Buy, 20);
    let cid = key.client_order_id();
    let pass1_filled_3 = format!(
        r#"{{"result":{{"hasNext":false,"orders":[{{"orderId":"ord-mono-1","clientOrderId":"{cid}","symbol":"005930","quantity":"5","execution":{{"filledQuantity":"3"}},"status":"PARTIAL_FILLED"}}]}}}}"#
    );
    let pass2_regressed_2 = format!(
        r#"{{"result":{{"hasNext":false,"orders":[{{"orderId":"ord-mono-1","clientOrderId":"{cid}","symbol":"005930","quantity":"5","execution":{{"filledQuantity":"2"}},"status":"PARTIAL_FILLED"}}]}}}}"#
    );
    let pass3_regressed_0 = format!(
        r#"{{"result":{{"hasNext":false,"orders":[{{"orderId":"ord-mono-1","clientOrderId":"{cid}","symbol":"005930","quantity":"5","execution":{{"filledQuantity":"0"}},"status":"OPEN"}}]}}}}"#
    );
    let server = MockTossReconcileServer::start(vec![
        json_ok(r#"{"result":{"orderId":"ord-mono-1"}}"#),
        json_ok(pass1_filled_3),
        json_ok(pass2_regressed_2),
        json_ok(pass3_regressed_0),
    ])?;
    let (broker, client) = build_broker_and_client(&server.origin)?;
    let ledger = TestLedger::new();
    let clock = in_session_clock()?;
    let rt = runtime()?;
    let pol = policy(&sc, "500000", "KRW", clock.0)?;
    let req = TossNewOrderRequest::limit("005930", OrderSide::Buy, 5, Decimal::from(70_000));
    let appr = approval(&sc, &key, &req, clock.0)?;
    let guard = TossWriteGuard {
        policy: &pol,
        approval: &appr,
        intent_key: &key,
        scope: &sc,
    };
    drop(rt.block_on(client.submit_order(&guard, &req, &ledger, &clock, deadline()?))?);

    let target = TossReconcileTarget::new(key.clone(), "005930").with_order_id("ord-mono-1");
    let first =
        rt.block_on(broker.toss_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        first,
        Observed::Known(ref s) if s.cumulative_filled.value() == "3" && s.open_remaining.value() == "2"
    ));

    for _ in 0..2 {
        let regressed =
            rt.block_on(broker.toss_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?;
        assert_eq!(
            regressed,
            Observed::Unknown {
                reason: "toss_reconcile_cumulative_filled_regressed".to_owned()
            }
        );
    }
    assert_eq!(
        ledger
            .snapshot(&key)
            .and_then(|r| r.reconciled)
            .map(|s| s.cumulative_filled.value()),
        Some("3".to_owned())
    );
    assert_eq!(server.finish()?.len(), 4);
    Ok(())
}
