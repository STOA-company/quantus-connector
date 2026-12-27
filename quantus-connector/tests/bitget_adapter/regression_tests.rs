//! Regression tests.
use std::collections::BTreeMap;

use qb_types::{time::Clock, Qty};
use quantus_connector::{
    bitget_attached_exit_fingerprint, bitget_ledger_record_unit, bitget_leverage_fingerprint,
    bitget_order_fingerprint, bitget_protection_client_oid, bitget_unprotected_exit_delta,
    BitgetAccountSettingOutcome, BitgetAlgoSubmitOutcome, BitgetAttachedExitRequest,
    BitgetExitKind, BitgetMarginMode, BitgetNewOrderRequest, BitgetOrderClient, BitgetOrderError,
    BitgetOrderSubmitOutcome, BitgetOrderUnit, BitgetSetLeverageRequest, BitgetWriteGuard,
    LedgerState, Mode, OrderLedgerPort, OrderSide, Product, ReconcileSnapshot, ReconcileStatus,
};
use rust_decimal::Decimal;

use crate::{
    ledger::TestBitgetLedger,
    server::{
        json_ok, run_async, test_approval, test_clock, test_config, test_deadline, test_intent,
        test_policy, test_scope, MockBitgetServer, TestResult,
    },
};

#[test]
fn protection_client_oid_matches_python_decimal_normalize() -> TestResult {
    let cases = [
        ("10", "qslce070dc3cc89479f82243f24c5a48"),
        ("10.0", "qslce070dc3cc89479f82243f24c5a48"),
        ("100", "qsl2bb7e9cff304ca09209482a055068"),
        ("1200", "qsl0fa3632ed23c5f7231e39523f71a3"),
        ("0.000001", "qslceef6e3a720654a4aee72d73c20f2"),
        ("0.0000001", "qsl32ce70d807c6e51728bc8e3864f45"),
        ("0.00000012", "qsl66d6877f2f19d6cd2384616b8107b"),
        ("1234567890", "qsla386ed331fe6a2ec7efb3c52c480c"),
        ("0.2500", "qslc20853b808ed86f91b93fc2cb832c"),
        ("1", "qsl27786e9949fe370ad97e02b0f410f"),
        ("1.2300", "qsle9e7a4117141fe3a181594f8f7337"),
    ];
    for (raw, expected) in cases {
        let dec = Decimal::from_str_exact(raw)?;
        assert_eq!(
            bitget_protection_client_oid("parent-oid-1", BitgetExitKind::StopLoss, dec),
            expected,
            "mismatch for {raw}"
        );
    }
    Ok(())
}

#[test]
fn set_leverage_verifies_current_and_response_margin_mode() -> TestResult {
    run_async(async {
        let srv = MockBitgetServer::start(vec![
            json_ok(r#"{"symbol":"BTCUSDT","marginCoin":"USDT","marginMode":"crossed"}"#),
            json_ok(r#"{"symbol":"BTCUSDT","marginCoin":"USDT","marginMode":"isolated"}"#),
            json_ok(r#"{"symbol":"BTCUSDT","marginMode":"crossed","leverage":"3"}"#),
            json_ok(r#"{"symbol":"BTCUSDT","marginCoin":"USDT","marginMode":"isolated"}"#),
            json_ok(r#"{"symbol":"BTCUSDT","leverage":"3"}"#),
        ])?;
        let client = BitgetOrderClient::new(test_config(&srv.origin))?;
        let (clock, dl) = (test_clock()?, test_deadline()?);
        let scope = test_scope(Product::Linear, Mode::Demo);
        let policy = test_policy(&scope, "100000")?;
        let req = BitgetSetLeverageRequest {
            symbol: "BTC/USDT:USDT".to_owned(),
            leverage: Decimal::from(3),
            margin_mode: BitgetMarginMode::Isolated,
            hold_side: None,
        };
        let k = test_intent("BTC/USDT:USDT", OrderSide::Buy, 21);
        let a = test_approval(&k, bitget_leverage_fingerprint(&scope, &req)?)?;
        let g = BitgetWriteGuard {
            policy: &policy,
            approval: &a,
            intent_key: &k,
            scope: &scope,
        };
        let err = client.set_leverage(&g, &req, &clock, dl).await;
        assert!(matches!(
            err,
            Err(BitgetOrderError::PreSendRejected { ref reason })
                if reason.starts_with("bitget_leverage_margin_mode_mismatch:")
        ));
        assert_eq!(srv.requests()?.len(), 1);

        let mismatch_resp = client.set_leverage(&g, &req, &clock, dl).await?;
        assert!(matches!(
            mismatch_resp,
            BitgetAccountSettingOutcome::Unknown { ref reason, .. }
                if reason.starts_with("bitget_setting_margin_mode_mismatch:")
        ));
        let missing_resp = client.set_leverage(&g, &req, &clock, dl).await?;
        assert!(matches!(
            missing_resp,
            BitgetAccountSettingOutcome::Unknown { ref reason, .. }
                if reason == "bitget_setting_missing_margin_mode"
        ));
        Ok(())
    })
}

fn make_reconcile(
    account_id: &str,
    cid: &str,
    vid: &str,
    accepted: &str,
    filled: &str,
    open: &str,
    now: qb_types::time::UtcInstant,
) -> Result<ReconcileSnapshot, Box<dyn std::error::Error>> {
    Ok(ReconcileSnapshot {
        account_id: account_id.to_owned(),
        client_order_id: cid.to_owned(),
        vendor_id: vid.to_owned(),
        accepted_qty: Qty::parse(accepted)?,
        cumulative_filled: Qty::parse(filled)?,
        confirmed_cancelled: Qty::parse("0")?,
        open_remaining: Qty::parse(open)?,
        fills: BTreeMap::new(),
        cancels: BTreeMap::new(),
        status: if open == "0" {
            ReconcileStatus::Closed
        } else {
            ReconcileStatus::Open
        },
        pages_fetched: 2,
        last_observed_at: now,
    })
}

fn sample_exit_req(
    kp: &quantus_connector::IntentKey,
    qty: Decimal,
    cum: Decimal,
    cid: &str,
    priors: Vec<quantus_connector::IntentKey>,
) -> BitgetAttachedExitRequest {
    BitgetAttachedExitRequest {
        parent_intent_key: kp.clone(),
        parent_order_id: "p-30".to_owned(),
        parent_client_oid: "p-cid-30".to_owned(),
        symbol: "BTC/USDT:USDT".to_owned(),
        entry_side: OrderSide::Buy,
        exit_kind: BitgetExitKind::StopLoss,
        qty,
        cumulative_filled_qty: cum,
        trigger_price: Decimal::from(58_000),
        client_oid: Some(cid.to_owned()),
        prior_exit_intent_keys: priors,
        already_protected_qty: Decimal::ZERO,
    }
}

#[test]
fn attached_exit_rejects_unreconciled_and_over_fill() -> TestResult {
    assert_eq!(
        bitget_unprotected_exit_delta(Decimal::new(7, 1), Decimal::new(4, 1), Decimal::new(1, 1)),
        Some(Decimal::new(3, 1))
    );
    assert_eq!(
        bitget_unprotected_exit_delta(Decimal::new(4, 1), Decimal::new(4, 1), Decimal::new(1, 1)),
        None
    );
    run_async(async {
        let srv = MockBitgetServer::start(vec![])?;
        let client = BitgetOrderClient::new(test_config(&srv.origin))?;
        let ledger = TestBitgetLedger::default();
        let (clock, dl) = (test_clock()?, test_deadline()?);
        let now = clock.now()?;
        let scope = test_scope(Product::Linear, Mode::Demo);
        let policy = test_policy(&scope, "100000")?;
        let kp = test_intent("BTC/USDT:USDT", OrderSide::Buy, 30);
        ledger.insert_accepted(kp.clone(), "p-cid-30", "p-30", "1.0", "USDT", now)?;

        let r0 = sample_exit_req(&kp, Decimal::new(4, 1), Decimal::new(4, 1), "sl-0", vec![]);
        let k0 = test_intent("BTC/USDT:USDT", OrderSide::Sell, 31);
        let a0 = test_approval(&k0, bitget_attached_exit_fingerprint(&scope, &r0)?)?;
        let g0 = BitgetWriteGuard {
            policy: &policy,
            approval: &a0,
            intent_key: &k0,
            scope: &scope,
        };
        assert!(matches!(
            client.submit_attached_exit(&g0, &r0, &ledger, &clock, dl).await,
            Err(BitgetOrderError::PreSendRejected { ref reason })
                if reason == "bitget_exit_parent_not_reconciled"
        ));

        let snap = make_reconcile(
            &scope.account_ref,
            "p-cid-30",
            "p-30",
            "1.0",
            "0.4",
            "0.6",
            now,
        )?;
        ledger.save_reconcile(&kp, &snap).await?;
        let r_over = sample_exit_req(&kp, Decimal::ONE, Decimal::new(4, 1), "sl-over", vec![]);
        let ao = test_approval(&k0, bitget_attached_exit_fingerprint(&scope, &r_over)?)?;
        let go = BitgetWriteGuard {
            policy: &policy,
            approval: &ao,
            intent_key: &k0,
            scope: &scope,
        };
        assert!(matches!(
            client.submit_attached_exit(&go, &r_over, &ledger, &clock, dl).await,
            Err(BitgetOrderError::PreSendRejected { ref reason })
                if reason == "bitget_exit_qty_exceeds_unprotected_fill"
        ));
        assert_eq!(srv.requests()?.len(), 0);
        Ok(())
    })
}

async fn try_exit(
    client: &BitgetOrderClient,
    scope: &quantus_connector::Scope,
    policy: &quantus_connector::PolicySnapshot,
    ledger: &TestBitgetLedger,
    key: quantus_connector::IntentKey,
    req: &BitgetAttachedExitRequest,
) -> Result<BitgetAlgoSubmitOutcome, BitgetOrderError> {
    let appr = test_approval(&key, bitget_attached_exit_fingerprint(scope, req)?);
    let Ok(approval) = appr else {
        return Err(BitgetOrderError::ClockFailure);
    };
    let guard = BitgetWriteGuard {
        policy,
        approval: &approval,
        intent_key: &key,
        scope,
    };
    let (Ok(clock), Ok(dl)) = (test_clock(), test_deadline()) else {
        return Err(BitgetOrderError::ClockFailure);
    };
    client
        .submit_attached_exit(&guard, req, ledger, &clock, dl)
        .await
}

async fn assert_exit_over_fill(
    client: &BitgetOrderClient,
    scope: &quantus_connector::Scope,
    policy: &quantus_connector::PolicySnapshot,
    ledger: &TestBitgetLedger,
    key: quantus_connector::IntentKey,
    req: &BitgetAttachedExitRequest,
) -> TestResult {
    let res = try_exit(client, scope, policy, ledger, key, req).await;
    assert!(matches!(
        res,
        Err(BitgetOrderError::PreSendRejected { ref reason })
            if reason == "bitget_exit_qty_exceeds_unprotected_fill"
    ));
    Ok(())
}

#[test]
fn attached_exit_tracks_prior_legs_across_partial_fills() -> TestResult {
    run_async(async {
        let srv = MockBitgetServer::start(vec![
            json_ok(r#"{"orderId":"algo-a","clientOid":"sl-leg-1"}"#),
            json_ok(r#"{"orderId":"algo-b","clientOid":"sl-leg-2"}"#),
        ])?;
        let client = BitgetOrderClient::new(test_config(&srv.origin))?;
        let ledger = TestBitgetLedger::default();
        let now = test_clock()?.now()?;
        let scope = test_scope(Product::Linear, Mode::Demo);
        let policy = test_policy(&scope, "100000")?;
        let kp = test_intent("BTC/USDT:USDT", OrderSide::Buy, 30);
        ledger.insert_accepted(kp.clone(), "p-cid-30", "p-30", "1.0", "USDT", now)?;
        let rec = |f, o| make_reconcile(&scope.account_ref, "p-cid-30", "p-30", "1.0", f, o, now);
        ledger.save_reconcile(&kp, &rec("0.4", "0.6")?).await?;

        let k1 = test_intent("BTC/USDT:USDT", OrderSide::Sell, 32);
        let r1 = sample_exit_req(
            &kp,
            Decimal::new(4, 1),
            Decimal::new(4, 1),
            "sl-leg-1",
            vec![],
        );
        let d1 = try_exit(&client, &scope, &policy, &ledger, k1.clone(), &r1).await?;
        let d2 = try_exit(&client, &scope, &policy, &ledger, k1.clone(), &r1).await?;
        assert!(matches!(d1, BitgetAlgoSubmitOutcome::Dispatched { .. }));
        assert!(matches!(
            d2,
            BitgetAlgoSubmitOutcome::AlreadyRecorded { .. }
        ));

        ledger.save_reconcile(&kp, &rec("0.7", "0.3")?).await?;
        let k2 = test_intent("BTC/USDT:USDT", OrderSide::Sell, 33);
        let rb = sample_exit_req(
            &kp,
            Decimal::new(4, 1),
            Decimal::new(7, 1),
            "sl-bad",
            vec![],
        );
        assert_exit_over_fill(&client, &scope, &policy, &ledger, k2.clone(), &rb).await?;
        let fresh = BitgetOrderClient::new(test_config(&srv.origin))?;
        let (d4, d7) = (Decimal::new(4, 1), Decimal::new(7, 1));
        let rfb = sample_exit_req(&kp, d4, d7, "sl-bad", vec![k1.clone()]);
        assert_exit_over_fill(&fresh, &scope, &policy, &ledger, k2.clone(), &rfb).await?;
        let r2 = sample_exit_req(
            &kp,
            Decimal::new(3, 1),
            Decimal::new(7, 1),
            "sl-leg-2",
            vec![k1],
        );
        let d3 = try_exit(&fresh, &scope, &policy, &ledger, k2, &r2).await?;
        assert!(matches!(d3, BitgetAlgoSubmitOutcome::Dispatched { .. }));
        assert_eq!(srv.requests()?.len(), 2);
        Ok(())
    })
}

#[test]
fn spot_market_buy_preserves_quote_coin_unit_in_ledger_and_replay() -> TestResult {
    run_async(async {
        let srv = MockBitgetServer::start(vec![json_ok(
            r#"{"orderId":"ord-q1","clientOid":"cid-q1"}"#,
        )])?;
        let client = BitgetOrderClient::new(test_config(&srv.origin))?;
        let ledger = TestBitgetLedger::default();
        let (clock, dl) = (test_clock()?, test_deadline()?);
        let scope = test_scope(Product::Spot, Mode::Demo);
        let policy = test_policy(&scope, "1000")?;
        let req = BitgetNewOrderRequest::market("BTC/USDT", OrderSide::Buy, Decimal::from(100))
            .with_client_oid("cid-q1");
        let key = test_intent("BTC/USDT", OrderSide::Buy, 41);
        let appr = test_approval(&key, bitget_order_fingerprint(&scope, &req)?)?;
        let guard = BitgetWriteGuard {
            policy: &policy,
            approval: &appr,
            intent_key: &key,
            scope: &scope,
        };

        let first = client
            .submit_order(&guard, &req, &ledger, &clock, dl)
            .await?;
        let BitgetOrderSubmitOutcome::Dispatched {
            record: Some(rec), ..
        } = first
        else {
            return Err("expected dispatched with record".into());
        };
        assert!(!matches!(rec.state, LedgerState::Accepted { .. }));
        assert_eq!(
            bitget_ledger_record_unit(&rec),
            Some(BitgetOrderUnit::QuoteCoin)
        );

        let replay = client
            .submit_order(&guard, &req, &ledger, &clock, dl)
            .await?;
        assert!(matches!(
            replay,
            BitgetOrderSubmitOutcome::AlreadyRecorded {
                ref record,
                unit: BitgetOrderUnit::QuoteCoin,
                requested_base_qty: None,
                requested_quote_amount: Some(q),
            } if q == Decimal::from(100)
                && bitget_ledger_record_unit(record) == Some(BitgetOrderUnit::QuoteCoin)
        ));
        assert_eq!(srv.requests()?.len(), 1);
        Ok(())
    })
}
