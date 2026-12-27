use quantus_connector::{
    BybitCancelOrderRequest, BybitCancelOutcome, BybitCancelSubmitOutcome, BybitErrorKind,
    BybitNewOrderRequest, BybitOrderDispatchOutcome, BybitOrderError, BybitOrderSubmitOutcome,
    BybitWriteGuard, LedgerState, Mode, OrderSide, Product,
};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    ledger::{
        build_client, cancel_approval, deadline, fixed_clock, intent, order_approval, policy,
        runtime, scope, TestLedger, TestResult,
    },
    server::{json_ok, json_status, MockBybitOrderServer, MockReply},
};

fn dispatch_linear_order(
    client: &quantus_connector::BybitOrderClient,
    ledger: &TestLedger,
    sc: &quantus_connector::Scope,
    pol: &quantus_connector::PolicySnapshot,
    leg_seq: u32,
) -> Result<BybitOrderSubmitOutcome, Box<dyn std::error::Error>> {
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let key = intent(&sc.account_ref, "BTC/USDT:USDT", OrderSide::Buy, leg_seq);
    let req = BybitNewOrderRequest::limit(
        "BTC/USDT:USDT",
        OrderSide::Buy,
        Decimal::from_str_exact("0.01")?,
        Decimal::from_str_exact("50000")?,
    );
    let appr = order_approval(sc, &key, &req, pol.generation)?;
    let guard = BybitWriteGuard {
        policy: pol,
        approval: &appr,
        intent_key: &key,
        scope: sc,
    };
    Ok(rt.block_on(client.submit_order(&guard, &req, ledger, &clock, deadline()?))?)
}

fn dispatch_cancel(
    client: &quantus_connector::BybitOrderClient,
    ledger: &TestLedger,
    sc: &quantus_connector::Scope,
    pol: &quantus_connector::PolicySnapshot,
    cancel_leg: u32,
    req: &BybitCancelOrderRequest,
) -> Result<Result<BybitCancelSubmitOutcome, BybitOrderError>, Box<dyn std::error::Error>> {
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let key = intent(&sc.account_ref, &req.symbol, OrderSide::Buy, cancel_leg);
    let appr = cancel_approval(sc, &key, req, pol.generation)?;
    let guard = BybitWriteGuard {
        policy: pol,
        approval: &appr,
        intent_key: &key,
        scope: sc,
    };
    Ok(rt.block_on(client.cancel_order(&guard, req, ledger, &clock, deadline()?)))
}

fn seed_spot_order(
    client: &quantus_connector::BybitOrderClient,
    ledger: &TestLedger,
    sc: &quantus_connector::Scope,
    pol: &quantus_connector::PolicySnapshot,
) -> Result<quantus_connector::IntentKey, Box<dyn std::error::Error>> {
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let orig_key = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, 1);
    let orig_req = BybitNewOrderRequest::limit(
        "BTC/USDT",
        OrderSide::Buy,
        Decimal::from_str_exact("0.01")?,
        Decimal::from_str_exact("50000")?,
    )
    .with_order_link_id("orig-link");
    let orig_appr = order_approval(sc, &orig_key, &orig_req, 1)?;
    let orig_guard = BybitWriteGuard {
        policy: pol,
        approval: &orig_appr,
        intent_key: &orig_key,
        scope: sc,
    };
    let placed =
        rt.block_on(client.submit_order(&orig_guard, &orig_req, ledger, &clock, deadline()?))?;
    assert!(matches!(
        placed,
        BybitOrderSubmitOutcome::Dispatched {
            outcome: BybitOrderDispatchOutcome::Accepted { .. },
            ..
        }
    ));
    Ok(orig_key)
}

#[test]
fn duplicate_order_link_id_110072_records_unknown_and_record_outcome_failure_returns_unknown(
) -> TestResult {
    let server = MockBybitOrderServer::start(vec![
        json_ok(r#"{"retCode":110072,"retMsg":"OrderLinkedID is duplicate","result":{}}"#),
        json_ok(r#"{"retCode":110007,"retMsg":"Insufficient balance","result":{}}"#),
        json_status(503, r#"{"retCode":0,"retMsg":"bad gateway"}"#),
        json_ok(r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"ord-persist-fail"}}"#),
    ])?;
    let client = build_client(&server.origin)?;
    let ledger = TestLedger::new();
    let sc = scope(Product::Linear, Mode::Demo);
    let pol = policy(&sc, "2000", 1)?;

    let o1 = dispatch_linear_order(&client, &ledger, &sc, &pol, 1)?;
    assert!(matches!(
        o1,
        BybitOrderSubmitOutcome::Dispatched {
            outcome: BybitOrderDispatchOutcome::Unknown { ref reason },
            record: Some(ref rec),
            ..
        } if reason.contains("110072") && matches!(rec.state, LedgerState::Unknown { .. })
    ));

    let o2 = dispatch_linear_order(&client, &ledger, &sc, &pol, 2)?;
    assert!(matches!(
        o2,
        BybitOrderSubmitOutcome::Dispatched {
            outcome: BybitOrderDispatchOutcome::Rejected {
                ret_code: 110007,
                error_kind: BybitErrorKind::InsufficientBalance,
                ..
            },
            record: Some(ref rec),
            ..
        } if matches!(rec.state, LedgerState::Rejected { .. })
    ));

    let o3 = dispatch_linear_order(&client, &ledger, &sc, &pol, 3)?;
    assert!(matches!(
        o3,
        BybitOrderSubmitOutcome::Dispatched {
            outcome: BybitOrderDispatchOutcome::Unknown { .. },
            ..
        }
    ));

    ledger.inject_next_record_outcome_failure("ledger_disk_full");
    let o4 = dispatch_linear_order(&client, &ledger, &sc, &pol, 4)?;
    assert!(matches!(
        o4,
        BybitOrderSubmitOutcome::Dispatched {
            outcome: BybitOrderDispatchOutcome::Unknown { ref reason },
            record: None,
            ..
        } if reason.contains("ledger_disk_full")
    ));

    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 4);
    assert!(reqs.iter().all(|r| r.sig_valid));
    Ok(())
}

#[test]
fn cancel_requires_ledger_pre_binding_and_ack_returns_cancel_pending_reconcile() -> TestResult {
    let server = MockBybitOrderServer::start(vec![
        json_ok(r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"ord-live-1"}}"#),
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"ord-live-1","orderLinkId":"orig-link"}}"#,
        ),
        MockReply::DropTcp,
    ])?;
    let client = build_client(&server.origin)?;
    let ledger = TestLedger::new();
    let sc = scope(Product::Spot, Mode::Demo);
    let pol = policy(&sc, "1000", 1)?;
    let orig_key = seed_spot_order(&client, &ledger, &sc, &pol)?;
    assert!(matches!(
        ledger.snapshot(&orig_key).map(|r| r.state),
        Some(LedgerState::Accepted { .. })
    ));

    let bad_req = BybitCancelOrderRequest::new(orig_key.clone(), "BTC/USDT", "wrong-order-id");
    assert!(matches!(
        dispatch_cancel(&client, &ledger, &sc, &pol, 2, &bad_req)?,
        Err(BybitOrderError::PreSendRejected { ref reason }) if reason == "bybit_cancel_order_id_mismatch"
    ));

    let missing_orig = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, 99);
    let missing_req = BybitCancelOrderRequest::new(missing_orig, "BTC/USDT", "ord-live-1");
    assert!(matches!(
        dispatch_cancel(&client, &ledger, &sc, &pol, 2, &missing_req)?,
        Err(BybitOrderError::PreSendRejected { ref reason }) if reason == "bybit_cancel_original_order_not_in_ledger"
    ));

    let cancel_req = BybitCancelOrderRequest::new(orig_key, "BTC/USDT", "ord-live-1")
        .with_order_link_id("orig-link");
    let cancelled = dispatch_cancel(&client, &ledger, &sc, &pol, 3, &cancel_req)??;
    assert!(matches!(
        cancelled,
        BybitCancelSubmitOutcome::Dispatched {
            outcome: BybitCancelOutcome::CancelPendingReconcile { ref order_id, .. },
            record: Some(ref rec),
            ..
        } if order_id == "ord-live-1" && matches!(rec.state, LedgerState::Unknown { .. })
    ));
    assert!(matches!(
        dispatch_cancel(&client, &ledger, &sc, &pol, 3, &cancel_req)??,
        BybitCancelSubmitOutcome::AlreadyRecorded { .. }
    ));
    assert!(matches!(
        dispatch_cancel(&client, &ledger, &sc, &pol, 4, &cancel_req)??,
        BybitCancelSubmitOutcome::Dispatched {
            outcome: BybitCancelOutcome::Unknown { .. },
            ..
        }
    ));

    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 3);
    assert!(reqs.iter().all(|r| r.sig_valid));
    let cancel_wire = reqs.get(1).ok_or("missing cancel req")?;
    assert_eq!(cancel_wire.path, "/v5/order/cancel");
    let body: Value = serde_json::from_slice(&cancel_wire.raw_body)?;
    assert_eq!(
        body.get("orderId").and_then(Value::as_str),
        Some("ord-live-1")
    );
    Ok(())
}

#[test]
fn inverse_symbol_bad_order_link_id_and_linear_market_ref_price_enforced_pre_send() -> TestResult {
    let server = MockBybitOrderServer::start(vec![])?;
    let client = build_client(&server.origin)?;
    let ledger = TestLedger::new();
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let sc = scope(Product::Linear, Mode::Demo);
    let pol = policy(&sc, "1000", 1)?;

    // Inverse symbol rejected pre-send (0 HTTP, 0 claim).
    let inv_req = BybitNewOrderRequest::limit(
        "BTC/USD:BTC",
        OrderSide::Buy,
        Decimal::from_str_exact("1")?,
        Decimal::from_str_exact("50000")?,
    );
    assert!(quantus_connector::bybit_order_fingerprint(&sc, &inv_req).is_err());

    // Invalid orderLinkId rejected pre-send.
    let bad_link = BybitNewOrderRequest::limit(
        "BTC/USDT:USDT",
        OrderSide::Buy,
        Decimal::from_str_exact("0.01")?,
        Decimal::from_str_exact("50000")?,
    )
    .with_order_link_id("bad space!");
    assert!(quantus_connector::bybit_order_fingerprint(&sc, &bad_link).is_err());

    // Linear Market without market_reference_price rejected pre-send.
    let lin_mkt = BybitNewOrderRequest::market(
        "BTC/USDT:USDT",
        OrderSide::Buy,
        Decimal::from_str_exact("0.01")?,
    );
    let key = intent(&sc.account_ref, "BTC/USDT:USDT", OrderSide::Buy, 10);
    let appr = order_approval(&sc, &key, &lin_mkt, 1)?;
    let guard = BybitWriteGuard {
        policy: &pol,
        approval: &appr,
        intent_key: &key,
        scope: &sc,
    };
    assert!(matches!(
        rt.block_on(client.submit_order(&guard, &lin_mkt, &ledger, &clock, deadline()?)),
        Err(BybitOrderError::PolicyRejected { ref reason }) if reason == "bybit_market_reference_price_required"
    ));

    assert_eq!(ledger.claim_calls(), 0);
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn non_usdt_linear_orders_rejected_pre_send_with_zero_http_and_zero_claims() -> TestResult {
    let server = MockBybitOrderServer::start(vec![])?;
    let client = build_client(&server.origin)?;
    let ledger = TestLedger::new();
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let sc = scope(Product::Linear, Mode::Demo);
    let pol = policy(&sc, "100000", 1)?;

    for (leg, sym) in [(20_u32, "BTC/USDC:USDC"), (21_u32, "ETH/BTC:BTC")] {
        let req = BybitNewOrderRequest::limit(
            sym,
            OrderSide::Buy,
            Decimal::from_str_exact("0.1")?,
            Decimal::from_str_exact("50000")?,
        );
        assert_eq!(
            quantus_connector::bybit_order_fingerprint(&sc, &req).err(),
            Some(BybitOrderError::PreSendRejected {
                reason: "bybit_linear_usdt_only".to_owned()
            })
        );
        let dummy_key = intent(&sc.account_ref, sym, OrderSide::Buy, leg);
        let dummy_appr = quantus_connector::ApprovalRecord {
            intent_key: dummy_key.clone(),
            fingerprint: quantus_connector::PayloadFingerprint::parse_hex("0".repeat(64))?,
            generation: 1,
            approval_ref: "app-non-usdt".to_owned(),
            approved_at: clock.0,
        };
        let guard = BybitWriteGuard {
            policy: &pol,
            approval: &dummy_appr,
            intent_key: &dummy_key,
            scope: &sc,
        };
        assert_eq!(
            rt.block_on(client.submit_order(&guard, &req, &ledger, &clock, deadline()?))
                .err(),
            Some(BybitOrderError::PreSendRejected {
                reason: "bybit_linear_usdt_only".to_owned()
            })
        );
    }
    assert_eq!(ledger.claim_calls(), 0);
    assert!(server.finish()?.is_empty());
    Ok(())
}
