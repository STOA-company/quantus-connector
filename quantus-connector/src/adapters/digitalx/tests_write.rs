//! Offline `127.0.0.1` loopback write, cancel, error-matrix, and reconcile tests for DigitalX.
#[cfg(test)]
mod cases {
    use qb_types::Observed;
    use rust_decimal::Decimal;

    use std::sync::atomic::Ordering;

    use crate::{
        adapters::digitalx::{
            errors::DigitalXErrorKind,
            order::{
                DigitalXCancelOrderRequest, DigitalXCancelOutcome, DigitalXCancelSubmitOutcome,
                DigitalXNewOrderRequest, DigitalXOrderDispatchOutcome, DigitalXOrderError,
                DigitalXOrderSubmitOutcome, DigitalXWriteGuard, DigitalXWritePolicy,
            },
            order_client::DigitalXOrderClient,
            order_gate::{digitalx_cancel_fingerprint, digitalx_order_fingerprint},
            reconcile_eval::evaluate_digitalx_reconcile,
            test_ledger::inner::FailOnceClaimLedger,
            test_support::inner::{
                clock_at, deadline_5s, runtime, LoopbackServer, MemLedger, MockResponse, TestResult,
            },
            tests::cases::{creds, dec, verify_hmac_wire, TS_SECS},
            types::{
                DigitalXConfig, DigitalXMyTrade, DigitalXOrderLookup, DigitalXOrderSnapshot,
                DigitalXOrderStatus, DigitalXOrderType, DigitalXStp, DigitalXTimeInForce,
            },
        },
        core::Mode,
        order::{ApprovalRecord, IntentKey, LedgerState, OrderLedgerPort, OrderSide},
    };

    fn intent(round: &str, sym: &str, side: OrderSide) -> IntentKey {
        IntentKey {
            round_id: round.to_owned(),
            account_id: "acct-dx-1".to_owned(),
            strategy_run_id: "run-1".to_owned(),
            instrument_id: sym.to_owned(),
            side,
            leg_seq: 1,
        }
    }

    fn policy() -> Result<DigitalXWritePolicy, Box<dyn std::error::Error>> {
        Ok(DigitalXWritePolicy {
            account_id: "acct-dx-1".to_owned(),
            mode: Mode::Demo,
            allow_orders: true,
            dry_run: false,
            revoked: false,
            generation: 1,
            max_notional: dec("10000000")?,
            expires_at: clock_at(TS_SECS + 3600)?.0,
        })
    }

    fn sample_limit(cid: &str) -> Result<DigitalXNewOrderRequest, Box<dyn std::error::Error>> {
        Ok(DigitalXNewOrderRequest {
            symbol: "XRP/USDT".to_owned(),
            side: OrderSide::Buy,
            order_type: DigitalXOrderType::Limit,
            amount: dec("2")?,
            price: Some(dec("100")?),
            time_in_force: Some(DigitalXTimeInForce::Gtc),
            best_nth: None,
            stp: Some(DigitalXStp::CancelTaker),
            price_protection: Some(true),
            price_protection_percent: Some(5),
            client_order_id: Some(cid.to_owned()),
            reference_price: None,
        })
    }

    #[test]
    fn order_place_dedup_and_cancel_ack_pending() -> TestResult {
        let srv = LoopbackServer::start(vec![
            MockResponse::json(200, r#"{"success":true,"data":{"orderId":"101"}}"#),
            MockResponse::json(200, r#"{"success":true,"data":{}}"#),
            MockResponse::json(
                200,
                r#"{"success":true,"data":{"orderId":"101","side":"buy","orderType":"limit","qty":"2","price":"100","filledQty":"0.5","status":"partiallyFilled","createdAt":1}}"#,
            ),
        ])?;
        let client = DigitalXOrderClient::new(DigitalXConfig::new(&srv.origin, creds()))?;
        let ledger = MemLedger::new(1);
        let clk = clock_at(TS_SECS)?;
        let dl = deadline_5s()?;
        let rt = runtime()?;
        let pol = policy()?;
        let req1 = sample_limit("walk:101")?;
        let ik1 = intent("r1", "XRP/USDT", OrderSide::Buy);
        let ap1 = ApprovalRecord {
            intent_key: ik1.clone(),
            fingerprint: digitalx_order_fingerprint(&ik1, &req1)?,
            generation: 1,
            approval_ref: "apr-1".to_owned(),
            approved_at: clk.0,
        };
        let g1 = DigitalXWriteGuard {
            policy: &pol,
            approval: &ap1,
            intent_key: &ik1,
            request_id: "req-1",
        };
        let out = rt.block_on(client.submit_order(&g1, &req1, &ledger, &clk, dl))?;
        let DigitalXOrderSubmitOutcome::Dispatched { outcome, .. } = out else {
            return Err("expected dispatched".into());
        };
        assert!(matches!(
            outcome.as_ref(),
            DigitalXOrderDispatchOutcome::AcceptedPending { order_id, .. } if order_id == "101"
        ));
        let post = srv.requests().first().cloned().ok_or("missing post")?;
        assert_eq!(post.method, "POST");
        assert!(verify_hmac_wire(&post.body)? && post.body.contains("stp=cancelTaker"));

        // In-instance duplicate rejected with 0 extra POST; fresh instance hits ledger AlreadyRecorded.
        assert!(matches!(
            rt.block_on(client.submit_order(&g1, &req1, &ledger, &clk, dl)),
            Err(DigitalXOrderError::DuplicateClientOrderId { .. })
        ));
        let fresh = DigitalXOrderClient::new(DigitalXConfig::new(&srv.origin, creds()))?;
        assert!(matches!(
            rt.block_on(fresh.submit_order(&g1, &req1, &ledger, &clk, dl))?,
            DigitalXOrderSubmitOutcome::AlreadyRecorded { .. }
        ));
        assert_eq!(srv.requests().len(), 1);

        assert_cancel_ack_pending(&client, &ledger, &pol, ik1, &clk, dl, &rt)
    }

    fn assert_cancel_ack_pending(
        client: &DigitalXOrderClient,
        ledger: &MemLedger,
        pol: &DigitalXWritePolicy,
        orig_intent: IntentKey,
        clk: &qb_types::time::FixedClock,
        dl: qb_types::time::Deadline,
        rt: &tokio::runtime::Runtime,
    ) -> TestResult {
        let creq = DigitalXCancelOrderRequest {
            symbol: "XRP/USDT".to_owned(),
            order_id: "101".to_owned(),
            original_intent_key: orig_intent,
        };
        let ikc = intent("r1-c", "XRP/USDT", OrderSide::Buy);
        let apc = ApprovalRecord {
            intent_key: ikc.clone(),
            fingerprint: digitalx_cancel_fingerprint(&ikc, &creq)?,
            generation: 1,
            approval_ref: "apr-c".to_owned(),
            approved_at: clk.0,
        };
        let gc = DigitalXWriteGuard {
            policy: pol,
            approval: &apc,
            intent_key: &ikc,
            request_id: "req-c",
        };
        let cout = rt.block_on(client.cancel_order(&gc, &creq, ledger, clk, dl))?;
        let DigitalXCancelSubmitOutcome::Dispatched { outcome: c_out, .. } = cout else {
            return Err("expected cancel dispatched".into());
        };
        assert!(matches!(
            c_out.as_ref(),
            DigitalXCancelOutcome::AckPendingReconcile {
                latest: Some(_),
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn error_classification_matrix_never_falsely_rejects_unknowns() -> TestResult {
        let srv = LoopbackServer::start(vec![
            MockResponse::json(
                503,
                r#"{"success":false,"error":{"code":503,"message":"BAD_REQUEST"}}"#,
            ),
            MockResponse::json_with_header(
                429,
                "Retry-After",
                "7",
                r#"{"success":false,"error":{"code":429,"message":"RATE_LIMIT"}}"#,
            ),
            MockResponse::json(
                200,
                r#"{"success":false,"error":{"code":400,"message":"NO_BALANCE"}}"#,
            ),
            MockResponse::json(
                400,
                r#"{"success":false,"error":{"code":400,"message":"DUPLICATE_CLIENT_ORDER_ID"}}"#,
            ),
            MockResponse::json(
                400,
                r#"{"success":false,"error":{"code":400,"message":"SIGNATURE_NOT_MATCH"}}"#,
            ),
            MockResponse::json(200, r#"{"success":true,"success":false}"#),
            MockResponse::DropTcp,
        ])?;
        let client = DigitalXOrderClient::new(DigitalXConfig::new(&srv.origin, creds()))?;
        let ledger = MemLedger::new(1);
        let clk = clock_at(TS_SECS)?;
        let dl = deadline_5s()?;
        let rt = runtime()?;
        let pol = policy()?;
        for (idx, tag) in [
            "e503", "e429", "enobal", "edup", "eauth", "edupkey", "edrop",
        ]
        .iter()
        .enumerate()
        {
            let r = sample_limit(&format!("cid-{tag}"))?;
            let ik = intent(tag, "XRP/USDT", OrderSide::Buy);
            let ap = ApprovalRecord {
                intent_key: ik.clone(),
                fingerprint: digitalx_order_fingerprint(&ik, &r)?,
                generation: 1,
                approval_ref: format!("apr-{tag}"),
                approved_at: clk.0,
            };
            let g = DigitalXWriteGuard {
                policy: &pol,
                approval: &ap,
                intent_key: &ik,
                request_id: tag,
            };
            let DigitalXOrderSubmitOutcome::Dispatched { outcome, .. } =
                rt.block_on(client.submit_order(&g, &r, &ledger, &clk, dl))?
            else {
                return Err("expected dispatched".into());
            };
            assert_err_case(idx, outcome.as_ref())?;
            if idx == 0 {
                let rec = rt.block_on(ledger.load_record(&ik))?.ok_or("rec")?;
                assert!(matches!(rec.state, LedgerState::Unknown { .. }));
            }
        }
        Ok(())
    }

    fn assert_err_case(idx: usize, outcome: &DigitalXOrderDispatchOutcome) -> TestResult {
        match idx {
            0 | 3 | 5 | 6 => assert!(matches!(
                outcome,
                DigitalXOrderDispatchOutcome::Unknown { .. }
            )),
            1 => assert!(matches!(
                outcome,
                DigitalXOrderDispatchOutcome::NotSent { wire }
                    if wire.kind == DigitalXErrorKind::RateLimited
                        && wire.retry_after.as_deref() == Some("7")
            )),
            2 => assert!(matches!(
                outcome,
                DigitalXOrderDispatchOutcome::Rejected { wire }
                    if wire.kind == DigitalXErrorKind::InsufficientBalance
            )),
            4 => assert!(matches!(
                outcome,
                DigitalXOrderDispatchOutcome::NotSent { wire }
                    if wire.kind == DigitalXErrorKind::Authentication && wire.code == "AUTH_REJECTED"
            )),
            _ => return Err("unexpected idx".into()),
        }
        Ok(())
    }

    #[test]
    fn reconcile_conservation_and_conflicting_duplicate_trade() -> TestResult {
        let srv = LoopbackServer::start(vec![
            MockResponse::json(
                200,
                r#"{"success":true,"data":{"orderId":"7","side":"sell","orderType":"limit","qty":"2","price":"100","filledQty":"0.5","status":"partiallyFilledCanceled","createdAt":1}}"#,
            ),
            MockResponse::json(
                200,
                r#"{"success":true,"data":[{"tradeId":"t1","orderId":"7","side":"sell","price":"100","qty":"0.5","feeQty":"0.01","feeCurrency":"USDT","tradedAt":2},{"tradeId":"t1","orderId":"7","side":"sell","price":"100","qty":"0.5","feeQty":"0.01","feeCurrency":"USDT","tradedAt":2}]}"#,
            ),
        ])?;
        let client = DigitalXOrderClient::new(DigitalXConfig::new(&srv.origin, creds()))?;
        let clk = clock_at(TS_SECS)?;
        let Observed::Known(rep) = runtime()?.block_on(client.reconcile_order(
            Mode::Demo,
            "XRP/USDT",
            &DigitalXOrderLookup::OrderId("7".to_owned()),
            &clk,
            deadline_5s()?,
        ))?
        else {
            return Err("expected known reconcile".into());
        };
        assert!(rep.is_closed && rep.matched_trades.len() == 1);
        assert_eq!(rep.confirmed_canceled_base, Some(dec("1.5")?));

        let snap = DigitalXOrderSnapshot {
            order_id: "7".to_owned(),
            client_order_id: None,
            symbol: "XRP/USDT".to_owned(),
            side: Some(OrderSide::Sell),
            order_type: Some(DigitalXOrderType::Limit),
            amount_base: Some(dec("2")?),
            amount_quote: None,
            cost_quote: None,
            price: Some(dec("100")?),
            filled_base: dec("0.5")?,
            remaining_base: Some(Decimal::ZERO),
            status: DigitalXOrderStatus::PartiallyFilledCanceled,
            raw_status: "partiallyFilledCanceled".to_owned(),
            created_at_ms: 1,
        };
        let t_a = DigitalXMyTrade {
            trade_id: "t1".to_owned(),
            order_id: "7".to_owned(),
            symbol: "XRP/USDT".to_owned(),
            side: Some(OrderSide::Sell),
            price: dec("100")?,
            qty: dec("0.5")?,
            fee_qty: Decimal::ZERO,
            fee_currency: "USDT".to_owned(),
            traded_at_ms: 2,
        };
        let mut t_b = t_a.clone();
        t_b.price = dec("101")?;
        assert!(matches!(
            evaluate_digitalx_reconcile(&snap, &[t_a, t_b]),
            Observed::Unknown { .. }
        ));
        Ok(())
    }

    #[test]
    fn transient_ledger_claim_failure_allows_retry_and_keeps_dedup() -> TestResult {
        let srv = LoopbackServer::start(vec![MockResponse::json(
            200,
            r#"{"success":true,"data":{"orderId":"303"}}"#,
        )])?;
        let client = DigitalXOrderClient::new(DigitalXConfig::new(&srv.origin, creds()))?;
        let (clk, dl, rt, pol) = (clock_at(TS_SECS)?, deadline_5s()?, runtime()?, policy()?);
        let req_gen = sample_limit("walk:retry-gen")?;
        let ik_gen = intent("r-gen", "XRP/USDT", OrderSide::Buy);
        let ap_gen = ApprovalRecord {
            intent_key: ik_gen.clone(),
            fingerprint: digitalx_order_fingerprint(&ik_gen, &req_gen)?,
            generation: 1,
            approval_ref: "apr-gen".to_owned(),
            approved_at: clk.0,
        };
        let g_gen = DigitalXWriteGuard {
            policy: &pol,
            approval: &ap_gen,
            intent_key: &ik_gen,
            request_id: "req-gen",
        };
        let gen_ledger = FailOnceClaimLedger::new(2);
        assert!(matches!(
            rt.block_on(client.submit_order(&g_gen, &req_gen, &gen_ledger, &clk, dl)),
            Err(DigitalXOrderError::LedgerUnavailable { .. })
        ));
        assert!(matches!(
            rt.block_on(client.submit_order(&g_gen, &req_gen, &gen_ledger, &clk, dl)),
            Err(DigitalXOrderError::GenerationMismatch {
                expected: 2,
                actual: 1
            })
        ));
        assert_eq!(gen_ledger.claim_calls.load(Ordering::SeqCst), 2);
        assert_eq!(srv.requests().len(), 0);

        let req_ok = sample_limit("walk:retry-ok")?;
        let ik_ok = intent("r-ok", "XRP/USDT", OrderSide::Buy);
        let ap_ok = ApprovalRecord {
            intent_key: ik_ok.clone(),
            fingerprint: digitalx_order_fingerprint(&ik_ok, &req_ok)?,
            generation: 1,
            approval_ref: "apr-ok".to_owned(),
            approved_at: clk.0,
        };
        let g_ok = DigitalXWriteGuard {
            policy: &pol,
            approval: &ap_ok,
            intent_key: &ik_ok,
            request_id: "req-ok",
        };
        let ok_ledger = FailOnceClaimLedger::new(1);
        assert!(matches!(
            rt.block_on(client.submit_order(&g_ok, &req_ok, &ok_ledger, &clk, dl)),
            Err(DigitalXOrderError::LedgerUnavailable { .. })
        ));
        assert!(matches!(
            rt.block_on(client.submit_order(&g_ok, &req_ok, &ok_ledger, &clk, dl))?,
            DigitalXOrderSubmitOutcome::Dispatched { .. }
        ));
        assert!(matches!(
            rt.block_on(client.submit_order(&g_ok, &req_ok, &ok_ledger, &clk, dl)),
            Err(DigitalXOrderError::DuplicateClientOrderId { .. })
        ));
        assert_eq!(srv.requests().len(), 1);
        Ok(())
    }
}
