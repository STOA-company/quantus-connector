//! TP/SL attached exits, `CancelLedgerPort` lifecycle, and UTA V3 fallback write tests.
use std::collections::BTreeMap;

use qb_types::{time::Clock, Qty};
use quantus_connector::{
    bitget_attached_exit_fingerprint, bitget_cancel_algo_fingerprint, bitget_cancel_fingerprint,
    bitget_floor_to_step, bitget_is_valid_client_oid, bitget_order_fingerprint,
    bitget_protection_client_oid, BitgetAlgoDispatchOutcome, BitgetAlgoSubmitOutcome,
    BitgetAttachedExitRequest, BitgetCancelAlgoOrderRequest, BitgetCancelAlgoOutcome,
    BitgetCancelAlgoSubmitOutcome, BitgetCancelOrderRequest, BitgetCancelOutcome,
    BitgetCancelSubmitOutcome, BitgetErrorKind, BitgetExitKind, BitgetMarginMode,
    BitgetNewOrderRequest, BitgetOrderClient, BitgetOrderDispatchOutcome, BitgetOrderError,
    BitgetOrderSubmitOutcome, BitgetPlanType, BitgetWriteGuard, CancelLinkState, Mode,
    OrderLedgerPort, OrderSide, Product, ReconcileSnapshot, ReconcileStatus,
};
use rust_decimal::Decimal;

use crate::{
    ledger::TestBitgetLedger,
    server::{
        err_code, json_ok, run_async, test_approval, test_clock, test_config, test_deadline,
        test_intent, test_policy, test_scope, MockBitgetServer, TestResult,
    },
};

#[test]
fn linear_tpsl_protection_ids_and_floor_step_match_reference() {
    assert_eq!(
        bitget_protection_client_oid(
            "parent-oid-1",
            BitgetExitKind::StopLoss,
            Decimal::new(2500, 4),
        ),
        "qslc20853b808ed86f91b93fc2cb832c"
    );
    assert_eq!(
        bitget_protection_client_oid(
            "parent-oid-1",
            BitgetExitKind::TakeProfit,
            Decimal::new(2500, 4),
        ),
        "qtp0c86f545e6c86b35b46f8633bfe6f"
    );
    assert_eq!(
        bitget_floor_to_step(Decimal::new(12345, 4), Decimal::new(1, 2)),
        Some(Decimal::new(123, 2))
    );
}

async fn seed_filled_parent(
    ledger: &TestBitgetLedger,
    ke: &quantus_connector::IntentKey,
    account_ref: &str,
    now: qb_types::time::UtcInstant,
) -> TestResult {
    ledger.insert_accepted(ke.clone(), "parent-oid-1", "p-1", "0.25", "USDT", now)?;
    ledger
        .save_reconcile(
            ke,
            &ReconcileSnapshot {
                account_id: account_ref.to_owned(),
                client_order_id: "parent-oid-1".to_owned(),
                vendor_id: "p-1".to_owned(),
                accepted_qty: Qty::parse("0.25")?,
                cumulative_filled: Qty::parse("0.25")?,
                confirmed_cancelled: Qty::parse("0")?,
                open_remaining: Qty::parse("0")?,
                fills: BTreeMap::new(),
                cancels: BTreeMap::new(),
                status: ReconcileStatus::Closed,
                pages_fetched: 2,
                last_observed_at: now,
            },
        )
        .await?;
    Ok(())
}

#[test]
fn linear_tpsl_exit_submit_and_cancel_failure_list_stay_unknown() -> TestResult {
    run_async(async {
        let srv = MockBitgetServer::start(vec![
            json_ok(r#"{"orderId":"algo-1","clientOid":"qslc20853b808ed86f91b93fc2cb832c"}"#),
            json_ok(
                r#"{"successList":[],"failureList":[{"orderId":"algo-1","errorCode":"43001","errorMsg":"already triggered"}]}"#,
            ),
        ])?;
        let client = BitgetOrderClient::new(test_config(&srv.origin))?;
        let ledger = TestBitgetLedger::default();
        let (clock, dl) = (test_clock()?, test_deadline()?);
        let scope = test_scope(Product::Linear, Mode::Demo);
        let policy = test_policy(&scope, "100000")?;
        let ke = test_intent("BTC/USDT:USDT", OrderSide::Buy, 3);
        seed_filled_parent(&ledger, &ke, &scope.account_ref, clock.now()?).await?;
        let exit_req = BitgetAttachedExitRequest {
            parent_intent_key: ke,
            parent_order_id: "p-1".to_owned(),
            parent_client_oid: "parent-oid-1".to_owned(),
            symbol: "BTC/USDT:USDT".to_owned(),
            entry_side: OrderSide::Buy,
            exit_kind: BitgetExitKind::StopLoss,
            qty: Decimal::new(25, 2),
            cumulative_filled_qty: Decimal::new(2500, 4),
            trigger_price: Decimal::from(58_000),
            client_oid: None,
            prior_exit_intent_keys: Vec::new(),
            already_protected_qty: Decimal::ZERO,
        };
        let kx = test_intent("BTC/USDT:USDT", OrderSide::Sell, 4);
        let ax = test_approval(&kx, bitget_attached_exit_fingerprint(&scope, &exit_req)?)?;
        let gx = BitgetWriteGuard {
            policy: &policy,
            approval: &ax,
            intent_key: &kx,
            scope: &scope,
        };
        assert!(matches!(
            client
                .submit_attached_exit(&gx, &exit_req, &ledger, &clock, dl)
                .await?,
            BitgetAlgoSubmitOutcome::Dispatched {
                outcome: BitgetAlgoDispatchOutcome::Accepted {
                    plan_type: BitgetPlanType::LossPlan,
                    ..
                },
                ..
            }
        ));
        let ca_req = BitgetCancelAlgoOrderRequest {
            original_exit_intent_key: kx,
            symbol: "BTC/USDT:USDT".to_owned(),
            algo_id: "algo-1".to_owned(),
            plan_type: BitgetPlanType::LossPlan,
        };
        let kca = test_intent("BTC/USDT:USDT", OrderSide::Sell, 5);
        let aca = test_approval(&kca, bitget_cancel_algo_fingerprint(&scope, &ca_req)?)?;
        let gca = BitgetWriteGuard {
            policy: &policy,
            approval: &aca,
            intent_key: &kca,
            scope: &scope,
        };
        assert!(matches!(
            client.cancel_algo_order(&gca, &ca_req, &ledger, &clock, dl).await?,
            BitgetCancelAlgoSubmitOutcome::Dispatched { outcome: BitgetCancelAlgoOutcome::Unknown { ref reason, .. }, .. } if reason.contains("43001")
        ));
        Ok(())
    })
}

#[test]
fn linear_entry_with_sl_and_cancel_ledger_port_replay() -> TestResult {
    run_async(async {
        let srv = MockBitgetServer::start(vec![
            json_ok(r#"{"orderId":"p-1","clientOid":"parent-oid-1"}"#),
            json_ok(r#"{"orderId":"p-1","clientOid":""}"#),
        ])?;
        let client = BitgetOrderClient::new(test_config(&srv.origin))?;
        let ledger = TestBitgetLedger::default();
        let (clock, dl) = (test_clock()?, test_deadline()?);
        let scope = test_scope(Product::Linear, Mode::Demo);
        let policy = test_policy(&scope, "100000")?;
        let entry = BitgetNewOrderRequest::limit(
            "BTC/USDT:USDT",
            OrderSide::Buy,
            Decimal::new(25, 2),
            Decimal::from(60_000),
        )
        .with_margin_mode(BitgetMarginMode::Isolated)
        .with_sl_px(Decimal::from(58_000))
        .with_client_oid("parent-oid-1");
        let ke = test_intent("BTC/USDT:USDT", OrderSide::Buy, 3);
        let ae = test_approval(&ke, bitget_order_fingerprint(&scope, &entry)?)?;
        let ge = BitgetWriteGuard {
            policy: &policy,
            approval: &ae,
            intent_key: &ke,
            scope: &scope,
        };
        assert!(matches!(
            client
                .submit_order(&ge, &entry, &ledger, &clock, dl)
                .await?,
            BitgetOrderSubmitOutcome::Dispatched {
                outcome: BitgetOrderDispatchOutcome::Accepted {
                    attached_exits_pending: true,
                    ..
                },
                ..
            }
        ));
        let c_req = BitgetCancelOrderRequest::new(ke, "BTC/USDT:USDT", "p-1");
        let kc = test_intent("BTC/USDT:USDT", OrderSide::Buy, 6);
        let ac = test_approval(&kc, bitget_cancel_fingerprint(&scope, &c_req)?)?;
        let gc = BitgetWriteGuard {
            policy: &policy,
            approval: &ac,
            intent_key: &kc,
            scope: &scope,
        };
        assert!(matches!(
            client
                .cancel_order(&gc, &c_req, &ledger, &clock, dl)
                .await?,
            BitgetCancelSubmitOutcome::Dispatched {
                outcome: BitgetCancelOutcome::CancelPendingReconcile { .. },
                ..
            }
        ));
        assert_eq!(
            ledger.cancel_link(&kc).map(|l| l.link_state),
            Some(CancelLinkState::Sent)
        );
        assert!(matches!(
            client
                .cancel_order(&gc, &c_req, &ledger, &clock, dl)
                .await?,
            BitgetCancelSubmitOutcome::AlreadyRecorded { .. }
        ));
        assert_eq!(srv.requests()?.len(), 2);
        Ok(())
    })
}

#[test]
fn uta_v3_refuses_isolated_downgrade_and_validates_client_oid() -> TestResult {
    run_async(async {
        assert!(bitget_is_valid_client_oid("qb.1:a/b_c-9"));
        assert!(!bitget_is_valid_client_oid(""));
        assert!(!bitget_is_valid_client_oid(&"a".repeat(33)));
        assert!(!bitget_is_valid_client_oid("bad id"));
        assert!(!bitget_is_valid_client_oid("bad$id"));

        let srv = MockBitgetServer::start(vec![err_code(400, "40085", "Unified Account mode")])?;
        let client = BitgetOrderClient::new(test_config(&srv.origin))?;
        let ledger = TestBitgetLedger::default();
        let clock = test_clock()?;
        let dl = test_deadline()?;
        let linear = test_scope(Product::Linear, Mode::Demo);
        let policy = test_policy(&linear, "100000")?;

        let iso_req = BitgetNewOrderRequest::limit(
            "BTC/USDT:USDT",
            OrderSide::Buy,
            Decimal::new(1, 2),
            Decimal::from(50_000),
        )
        .with_margin_mode(BitgetMarginMode::Isolated);
        let k1 = test_intent("BTC/USDT:USDT", OrderSide::Buy, 1);
        let a1 = test_approval(&k1, bitget_order_fingerprint(&linear, &iso_req)?)?;
        let g1 = BitgetWriteGuard {
            policy: &policy,
            approval: &a1,
            intent_key: &k1,
            scope: &linear,
        };
        let r1 = client
            .submit_order(&g1, &iso_req, &ledger, &clock, dl)
            .await?;
        assert!(matches!(
            r1,
            BitgetOrderSubmitOutcome::Dispatched {
                outcome: BitgetOrderDispatchOutcome::Rejected { ref code, error_kind: BitgetErrorKind::UnifiedAccountMode, .. },
                ..
            } if code == "40085"
        ));
        assert!(client.is_uta_active());

        let k2 = test_intent("BTC/USDT:USDT", OrderSide::Buy, 2);
        let a2 = test_approval(&k2, bitget_order_fingerprint(&linear, &iso_req)?)?;
        let g2 = BitgetWriteGuard {
            policy: &policy,
            approval: &a2,
            intent_key: &k2,
            scope: &linear,
        };
        assert!(matches!(
            client.submit_order(&g2, &iso_req, &ledger, &clock, dl).await,
            Err(BitgetOrderError::PreSendRejected { reason }) if reason == "bitget_uta_isolated_margin_unsupported"
        ));
        assert_eq!(srv.requests()?.len(), 1);
        Ok(())
    })
}

#[test]
fn uta_v3_crossed_reduce_only_fallback_uses_lowercase_yes() -> TestResult {
    run_async(async {
        let srv = MockBitgetServer::start(vec![
            err_code(400, "40085", "Unified Account mode"),
            json_ok(r#"{"orderId":"u-9001","clientOid":"uta-cid-1"}"#),
        ])?;
        let client = BitgetOrderClient::new(test_config(&srv.origin))?;
        let ledger = TestBitgetLedger::default();
        let linear = test_scope(Product::Linear, Mode::Demo);
        let policy = test_policy(&linear, "100000")?;
        let ro_req = BitgetNewOrderRequest::limit(
            "BTC/USDT:USDT",
            OrderSide::Sell,
            Decimal::new(1, 2),
            Decimal::from(60_000),
        )
        .with_reduce_only(true)
        .with_client_oid("uta-cid-1");
        let k3 = test_intent("BTC/USDT:USDT", OrderSide::Sell, 3);
        let a3 = test_approval(&k3, bitget_order_fingerprint(&linear, &ro_req)?)?;
        let g3 = BitgetWriteGuard {
            policy: &policy,
            approval: &a3,
            intent_key: &k3,
            scope: &linear,
        };
        let r3 = client
            .submit_order(&g3, &ro_req, &ledger, &test_clock()?, test_deadline()?)
            .await?;
        assert!(matches!(
            r3,
            BitgetOrderSubmitOutcome::Dispatched {
                outcome: BitgetOrderDispatchOutcome::Accepted {
                    used_uta_v3: true,
                    ..
                },
                ..
            }
        ));
        let reqs = srv.requests()?;
        assert_eq!(
            reqs.first().ok_or("r0")?.body_json()?.get("reduceOnly"),
            Some(&serde_json::json!("YES"))
        );
        let v3_req = reqs.get(1).ok_or("r1")?;
        assert_eq!(v3_req.target, "/api/v3/trade/place-order");
        let v3_body = v3_req.body_json()?;
        assert_eq!(v3_body.get("reduceOnly"), Some(&serde_json::json!("yes")));
        assert_eq!(
            v3_body.get("category"),
            Some(&serde_json::json!("USDT-FUTURES"))
        );
        assert_eq!(v3_body.get("qty"), Some(&serde_json::json!("0.01")));
        assert_eq!(v3_body.get("timeInForce"), Some(&serde_json::json!("gtc")));
        Ok(())
    })
}
