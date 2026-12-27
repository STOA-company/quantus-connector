use qb_types::time::FixedClock;
use quantus_connector::{
    LedgerState, Market, Mode, OrderSide, PolicySnapshot, Scope, TossCancelOrderRequest,
    TossCancelOutcome, TossCancelSubmitOutcome, TossNewOrderRequest, TossOrderClient,
    TossOrderDispatchOutcome, TossOrderError, TossOrderSubmitOutcome, TossWriteGuard,
};
use rust_decimal::Decimal;

use crate::{
    ledger::{
        build_client, cancel_approval, deadline, in_session_clock, intent, policy, runtime, scope,
        TestLedger, TestResult,
    },
    order_tests::submit_order_once,
    server::{json_ok, json_status, MockReply, MockTossOrderServer},
};

fn dispatch_kr_limit(
    client: &TossOrderClient,
    ledger: &TestLedger,
    sc: &Scope,
    pol: &PolicySnapshot,
    clock: &FixedClock,
    leg_seq: u32,
) -> Result<TossOrderSubmitOutcome, Box<dyn std::error::Error>> {
    let req = TossNewOrderRequest::limit("005930", OrderSide::Buy, 2, Decimal::from(70_000));
    Ok(submit_order_once(
        client, ledger, sc, pol, clock, &req, leg_seq,
    )??)
}

fn dispatch_cancel(
    client: &TossOrderClient,
    ledger: &TestLedger,
    sc: &Scope,
    pol: &PolicySnapshot,
    clock: &FixedClock,
    req: &TossCancelOrderRequest,
    leg_seq: u32,
) -> Result<Result<TossCancelSubmitOutcome, TossOrderError>, Box<dyn std::error::Error>> {
    let rt = runtime()?;
    let key = intent(&sc.account_ref, &req.symbol, OrderSide::Buy, leg_seq);
    let appr = cancel_approval(sc, &key, req, pol.generation, clock.0)?;
    let guard = TossWriteGuard {
        policy: pol,
        approval: &appr,
        intent_key: &key,
        scope: sc,
    };
    Ok(rt.block_on(client.cancel_order(&guard, req, ledger, clock, deadline()?)))
}

#[test]
fn uncertain_write_faults_record_unknown_and_replay_returns_already_recorded() -> TestResult {
    let server = MockTossOrderServer::start(vec![
        json_status(
            408,
            r#"{"error":{"code":"request-timeout","message":"SECRET_408"}}"#,
        ),
        json_status(
            409,
            r#"{"error":{"code":"request-in-progress","message":"SECRET_409"}}"#,
        ),
        json_status(
            422,
            r#"{"error":{"code":"idempotency-key-conflict","message":"SECRET"}}"#,
        ),
        MockReply::DropTcp,
        json_ok(r#"{"result":{"orderId":"ord-persist-fail"}}"#),
    ])?;
    let client = build_client(&server.origin, false, false, false)?;
    let ledger = TestLedger::new();
    let clock = in_session_clock()?;
    let sc = scope(Market::Kr, Mode::Demo);
    let pol = policy(&sc, "500000", "KRW", 1, clock.0)?;

    for leg in 1_u32..=4 {
        let first = dispatch_kr_limit(&client, &ledger, &sc, &pol, &clock, leg)?;
        assert!(matches!(
            first,
            TossOrderSubmitOutcome::Dispatched {
                outcome: TossOrderDispatchOutcome::Unknown { .. },
                record: Some(ref rec),
                ..
            } if matches!(rec.state, LedgerState::Unknown { .. })
        ));
        let replay = dispatch_kr_limit(&client, &ledger, &sc, &pol, &clock, leg)?;
        assert!(matches!(
            replay,
            TossOrderSubmitOutcome::AlreadyRecorded { .. }
        ));
    }

    ledger.inject_next_record_outcome_failure("disk_full");
    let persist_fail = dispatch_kr_limit(&client, &ledger, &sc, &pol, &clock, 5)?;
    assert!(matches!(
        persist_fail,
        TossOrderSubmitOutcome::Dispatched {
            outcome: TossOrderDispatchOutcome::Unknown { ref reason },
            record: None,
            ..
        } if reason.contains("disk_full")
    ));
    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 5);
    assert!(reqs
        .iter()
        .all(|r| r.method == "POST" && r.path == "/api/v1/orders"));
    Ok(())
}

#[test]
fn definite_4xx_sanitizes_code_hides_vendor_message_and_never_replays() -> TestResult {
    let server = MockTossOrderServer::start(vec![
        json_status(
            401,
            r#"{"error":{"code":"token-revoked","message":"SECRET_VENDOR_MSG"}}"#,
        ),
        json_status(
            400,
            r#"{"error":{"code":"bad code!","message":"SECRET_VENDOR_MSG"}}"#,
        ),
    ])?;
    let client = build_client(&server.origin, false, false, false)?;
    let ledger = TestLedger::new();
    let clock = in_session_clock()?;
    let sc = scope(Market::Kr, Mode::Demo);
    let pol = policy(&sc, "500000", "KRW", 1, clock.0)?;

    let rej_401 = dispatch_kr_limit(&client, &ledger, &sc, &pol, &clock, 1)?;
    assert!(!format!("{rej_401:?}").contains("SECRET_VENDOR_MSG"));
    assert!(matches!(
        rej_401,
        TossOrderSubmitOutcome::Dispatched {
            outcome: TossOrderDispatchOutcome::Rejected {
                status_code: 401,
                code: Some(ref code),
            },
            record: Some(ref rec),
            ..
        } if code == "token-revoked" && matches!(rec.state, LedgerState::Rejected { .. })
    ));

    let rej_400 = dispatch_kr_limit(&client, &ledger, &sc, &pol, &clock, 2)?;
    assert!(!format!("{rej_400:?}").contains("SECRET_VENDOR_MSG"));
    assert!(matches!(
        rej_400,
        TossOrderSubmitOutcome::Dispatched {
            outcome: TossOrderDispatchOutcome::Rejected {
                status_code: 400,
                code: None,
            },
            ..
        }
    ));
    assert_eq!(server.finish()?.len(), 2);
    Ok(())
}

#[test]
fn cancel_rejects_partial_qty_pre_post_and_full_remaining_ack_is_pending_reconcile() -> TestResult {
    let open_orders_resp = r#"{"result":{"hasNext":false,"orders":[
        {"orderId":"ord-42","symbol":"005930","quantity":"5","execution":{"filledQuantity":"2"},"status":"PARTIALLY_FILLED"}
    ]}}"#;
    let server = MockTossOrderServer::start(vec![
        json_ok(r#"{"result":{"orderId":"ord-42"}}"#),
        json_ok(open_orders_resp),
        json_ok(open_orders_resp),
        json_ok(r#"{"result":{"orderId":"cncl-99","status":"CANCEL_SUBMITTED"}}"#),
    ])?;
    let client = build_client(&server.origin, false, false, false)?;
    let ledger = TestLedger::new();
    let clock = in_session_clock()?;
    let sc = scope(Market::Kr, Mode::Demo);
    let pol = policy(&sc, "500000", "KRW", 1, clock.0)?;

    let orig_req = TossNewOrderRequest::limit("005930", OrderSide::Buy, 5, Decimal::from(70_000));
    drop(submit_order_once(
        &client, &ledger, &sc, &pol, &clock, &orig_req, 1,
    )??);
    let orig_key = intent(&sc.account_ref, "005930", OrderSide::Buy, 1);

    let partial =
        TossCancelOrderRequest::new(orig_key.clone(), "005930", "ord-42", Decimal::from(2));
    assert!(matches!(
        dispatch_cancel(&client, &ledger, &sc, &pol, &clock, &partial, 2)?,
        Err(TossOrderError::PreSendRejected { ref reason }) if reason == "toss_cancel_requires_full_remaining_quantity"
    ));
    assert_eq!(ledger.claim_calls(), 1);

    let full = TossCancelOrderRequest::new(orig_key, "005930", "ord-42", Decimal::from(3));
    let cancelled = dispatch_cancel(&client, &ledger, &sc, &pol, &clock, &full, 3)??;
    assert!(matches!(
        cancelled,
        TossCancelSubmitOutcome::Dispatched {
            outcome: TossCancelOutcome::CancelPendingReconcile {
                ref order_id,
                ack_order_id: Some(ref ack_id),
                ref ack_status,
            },
            record: Some(ref rec),
            ..
        } if order_id == "ord-42" && ack_id == "cncl-99" && ack_status == "CANCEL_SUBMITTED"
            && matches!(rec.state, LedgerState::Unknown { .. })
    ));
    let replay = dispatch_cancel(&client, &ledger, &sc, &pol, &clock, &full, 3)??;
    assert!(matches!(
        replay,
        TossCancelSubmitOutcome::AlreadyRecorded { .. }
    ));

    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 4);
    assert_eq!(
        reqs.get(1).map(|r| r.raw_query.as_str()),
        Some("status=OPEN&symbol=005930")
    );
    assert_eq!(
        reqs.get(3).map(|r| (r.method.as_str(), r.path.as_str())),
        Some(("POST", "/api/v1/orders/ord-42/cancel"))
    );
    let full_key = intent(&sc.account_ref, "005930", OrderSide::Buy, 3);
    assert!(ledger
        .snapshot(&full_key)
        .is_some_and(|r| matches!(r.state, LedgerState::Unknown { .. })));
    Ok(())
}

#[test]
fn payload_conflict_and_unconfirmed_or_mismatched_cancel_pre_binding_reject_with_zero_http(
) -> TestResult {
    let server = MockTossOrderServer::start(vec![json_ok(r#"{"result":{"orderId":"ord-77"}}"#)])?;
    let client = build_client(&server.origin, false, false, false)?;
    let ledger = TestLedger::new();
    let clock = in_session_clock()?;
    let sc = scope(Market::Kr, Mode::Demo);
    let pol = policy(&sc, "500000", "KRW", 1, clock.0)?;

    let orig_req = TossNewOrderRequest::limit("005930", OrderSide::Buy, 2, Decimal::from(70_000));
    drop(submit_order_once(
        &client, &ledger, &sc, &pol, &clock, &orig_req, 1,
    )??);
    let orig_key = intent(&sc.account_ref, "005930", OrderSide::Buy, 1);

    let diff_req = TossNewOrderRequest::limit("005930", OrderSide::Buy, 3, Decimal::from(70_000));
    assert!(matches!(
        submit_order_once(&client, &ledger, &sc, &pol, &clock, &diff_req, 1)?,
        Err(TossOrderError::Conflict(_))
    ));
    let wrong_oid =
        TossCancelOrderRequest::new(orig_key, "005930", "wrong-order-id", Decimal::from(2));
    assert!(matches!(
        dispatch_cancel(&client, &ledger, &sc, &pol, &clock, &wrong_oid, 2)?,
        Err(TossOrderError::PreSendRejected { ref reason }) if reason == "toss_cancel_order_id_mismatch"
    ));
    let missing_key = intent(&sc.account_ref, "005930", OrderSide::Buy, 99);
    let missing_req =
        TossCancelOrderRequest::new(missing_key, "005930", "ord-77", Decimal::from(2));
    assert!(matches!(
        dispatch_cancel(&client, &ledger, &sc, &pol, &clock, &missing_req, 3)?,
        Err(TossOrderError::PreSendRejected { ref reason }) if reason == "toss_cancel_original_order_not_in_ledger"
    ));

    assert_eq!(server.finish()?.len(), 1);
    Ok(())
}
