//! Offline `127.0.0.1` loopback place, amend, cancel-activity, and 401 no-retry tests for Saxo.
#[cfg(test)]
mod cases {
    use crate::{
        adapters::{
            digitalx::test_support::inner::{
                clock_at, deadline_5s, runtime, LoopbackServer, MemLedger, MockResponse, TestResult,
            },
            saxo::{
                order::{
                    SaxoAmendOrderRequest, SaxoCancelOrderRequest, SaxoCancelOutcome,
                    SaxoCancelSubmitOutcome, SaxoNewOrderRequest, SaxoOrderDispatchOutcome,
                    SaxoOrderSubmitOutcome, SaxoWriteGuard, SaxoWritePolicy,
                },
                order_client::SaxoOrderClient,
                order_wire::{
                    saxo_amend_fingerprint, saxo_cancel_fingerprint, saxo_order_fingerprint,
                },
                reject_codes::{SaxoRejectKind, SaxoWriteFailure},
                tests::cases::{dec, demo_cfg, NOW_SECS},
                types::{SaxoDurationType, SaxoMarket, SaxoOrderStatus, SaxoOrderType},
            },
        },
        core::Mode,
        order::{ApprovalRecord, IntentKey, OrderSide, PayloadFingerprint},
    };

    fn intent(round: &str, sym: &str, side: OrderSide) -> IntentKey {
        IntentKey {
            round_id: round.to_owned(),
            account_id: "acct-saxo-1".to_owned(),
            strategy_run_id: "strat-1".to_owned(),
            instrument_id: sym.to_owned(),
            side,
            leg_seq: 1,
        }
    }

    fn policy() -> Result<SaxoWritePolicy, Box<dyn std::error::Error>> {
        Ok(SaxoWritePolicy {
            account_id: "acct-saxo-1".to_owned(),
            mode: Mode::Demo,
            allow_orders: true,
            dry_run: false,
            revoked: false,
            generation: 1,
            max_notional: dec("1000000")?,
            expires_at: clock_at(NOW_SECS + 3600)?.0,
        })
    }

    fn approval(
        ik: &IntentKey,
        fp: PayloadFingerprint,
        r: &str,
    ) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
        Ok(ApprovalRecord {
            intent_key: ik.clone(),
            fingerprint: fp,
            generation: 1,
            approval_ref: r.to_owned(),
            approved_at: clock_at(NOW_SECS)?.0,
        })
    }

    fn sg_stop_limit(clk_secs: i64) -> Result<SaxoNewOrderRequest, Box<dyn std::error::Error>> {
        Ok(SaxoNewOrderRequest {
            symbol: "D05".to_owned(),
            market: SaxoMarket::Sg,
            side: OrderSide::Buy,
            order_type: SaxoOrderType::StopLimit,
            quantity: 10,
            price: Some(dec("35.25")?),
            stop_price: Some(dec("35.00")?),
            duration: SaxoDurationType::Gtd,
            expire_at: Some(clock_at(clk_secs + 86_400)?.0),
            client_key: Some("sg-ref-1".to_owned()),
            reference_price: None,
        })
    }

    #[test]
    fn place_dedup_and_amend_total_with_preserved_duration() -> TestResult {
        let srv = LoopbackServer::start(vec![
            MockResponse::json(201, r#"{"OrderId":"500","ExternalReference":"sg-ref-1"}"#),
            MockResponse::json(
                200,
                r#"{"Data":[{"OrderId":"500","Uic":2050,"AssetType":"Stock","Amount":10,"FilledAmount":3,"Status":"Working","Duration":{"DurationType":"DayOrder"}}]}"#,
            ),
            MockResponse::json(200, r#"{"OrderId":"500"}"#),
        ])?;
        let (oc, ledger, clk, dl, rt, pol) = (
            SaxoOrderClient::new(demo_cfg(&srv.origin))?,
            MemLedger::new(1),
            clock_at(NOW_SECS)?,
            deadline_5s()?,
            runtime()?,
            policy()?,
        );
        let req = sg_stop_limit(NOW_SECS)?;
        let ik = intent("p1", "D05", OrderSide::Buy);
        let ap = approval(&ik, saxo_order_fingerprint(&ik, &req)?, "a-p1")?;
        let g = SaxoWriteGuard {
            policy: &pol,
            approval: &ap,
            intent_key: &ik,
            request_id: "r-p1",
        };
        let SaxoOrderSubmitOutcome::Dispatched { outcome, .. } =
            rt.block_on(oc.submit_order(&g, &req, &ledger, &clk, dl))?
        else {
            return Err("expected dispatched".into());
        };
        assert!(
            matches!(outcome.as_ref(), SaxoOrderDispatchOutcome::Accepted { snapshot } if snapshot.order_id == "500")
        );
        let post_body = srv
            .requests()
            .first()
            .map(|r| r.body.clone())
            .unwrap_or_default();
        assert!(
            post_body.contains("\"OrderPrice\":35.25")
                && post_body.contains("\"StopLimitPrice\":35")
        );
        assert!(matches!(
            rt.block_on(oc.submit_order(&g, &req, &ledger, &clk, dl))?,
            SaxoOrderSubmitOutcome::AlreadyRecorded { .. }
        ));
        assert_eq!(srv.requests().len(), 1);

        verify_amend_total(&oc, &srv, &ledger, &pol, &clk, dl, &rt)
    }

    fn verify_amend_total(
        oc: &SaxoOrderClient,
        srv: &LoopbackServer,
        ledger: &MemLedger,
        pol: &SaxoWritePolicy,
        clk: &qb_types::time::FixedClock,
        dl: qb_types::time::Deadline,
        rt: &tokio::runtime::Runtime,
    ) -> TestResult {
        let amend = SaxoAmendOrderRequest {
            order_id: "500".to_owned(),
            symbol: "D05".to_owned(),
            market: SaxoMarket::Sg,
            side: OrderSide::Buy,
            order_type: SaxoOrderType::Limit,
            new_remaining_qty: 5,
            price: Some(dec("34.75")?),
            stop_price: None,
            duration: None,
            expire_at: None,
            reference_price: None,
        };
        let ik_am = intent("am1", "D05", OrderSide::Buy);
        let ap_am = approval(&ik_am, saxo_amend_fingerprint(&ik_am, &amend)?, "a-am")?;
        let g_am = SaxoWriteGuard {
            policy: pol,
            approval: &ap_am,
            intent_key: &ik_am,
            request_id: "r-am",
        };
        let SaxoOrderSubmitOutcome::Dispatched { outcome: ao, .. } =
            rt.block_on(oc.amend_order(&g_am, &amend, ledger, clk, dl))?
        else {
            return Err("expected amend dispatched".into());
        };
        assert!(
            matches!(ao.as_ref(), SaxoOrderDispatchOutcome::Accepted { snapshot } if snapshot.quantity == dec("8")? && snapshot.filled == dec("3")?)
        );
        let patch_body = srv
            .requests()
            .get(2)
            .map(|r| r.body.clone())
            .unwrap_or_default();
        assert!(
            patch_body.contains("\"Amount\":8")
                && patch_body.contains("\"DurationType\":\"DayOrder\"")
        );
        Ok(())
    }

    #[test]
    fn cancel_closes_only_on_confirmed_last_activity_with_filled_amount() -> TestResult {
        let srv = LoopbackServer::start(vec![
            MockResponse::json(201, r#"{"OrderId":"500","ExternalReference":"sg-ref-1"}"#),
            MockResponse::json(200, r#"{"Orders":[{"OrderId":"500"}]}"#),
            MockResponse::json(200, r#"{"Data":[]}"#),
            MockResponse::json(
                200,
                r#"{"Data":[{"OrderId":"500","Uic":2050,"AssetType":"Stock","Status":"Cancelled","SubStatus":"Confirmed","Amount":8}]}"#,
            ),
            MockResponse::json(200, r#"{"Orders":[{"OrderId":"500"}]}"#),
            MockResponse::json(200, r#"{"Data":[]}"#),
            MockResponse::json(
                200,
                r#"{"Data":[{"OrderId":"500","Uic":2050,"AssetType":"Stock","Status":"FinalFill","SubStatus":"Confirmed","Amount":8,"FilledAmount":8,"AveragePrice":34.5}]}"#,
            ),
        ])?;
        let (oc, ledger, clk, dl, rt, pol) = (
            SaxoOrderClient::new(demo_cfg(&srv.origin))?,
            MemLedger::new(1),
            clock_at(NOW_SECS)?,
            deadline_5s()?,
            runtime()?,
            policy()?,
        );
        let req = sg_stop_limit(NOW_SECS)?;
        let ik = intent("p1", "D05", OrderSide::Buy);
        let ap = approval(&ik, saxo_order_fingerprint(&ik, &req)?, "a")?;
        let g = SaxoWriteGuard {
            policy: &pol,
            approval: &ap,
            intent_key: &ik,
            request_id: "r",
        };
        drop(rt.block_on(oc.submit_order(&g, &req, &ledger, &clk, dl))?);

        let creq = SaxoCancelOrderRequest {
            order_id: "500".to_owned(),
            symbol: "D05".to_owned(),
            market: SaxoMarket::Sg,
            original_intent_key: ik,
        };
        let ik1 = intent("c1", "D05", OrderSide::Buy);
        let ap1 = approval(&ik1, saxo_cancel_fingerprint(&ik1, &creq)?, "c1")?;
        let gc1 = SaxoWriteGuard {
            policy: &pol,
            approval: &ap1,
            intent_key: &ik1,
            request_id: "rc1",
        };
        let SaxoCancelSubmitOutcome::Dispatched { outcome: o1, .. } =
            rt.block_on(oc.cancel_order(&gc1, &creq, &ledger, &clk, dl))?
        else {
            return Err("expected c1".into());
        };
        assert!(matches!(
            o1.as_ref(),
            SaxoCancelOutcome::UnknownPendingReconcile { .. }
        ));

        let ik2 = intent("c2", "D05", OrderSide::Buy);
        let ap2 = approval(&ik2, saxo_cancel_fingerprint(&ik2, &creq)?, "c2")?;
        let gc2 = SaxoWriteGuard {
            policy: &pol,
            approval: &ap2,
            intent_key: &ik2,
            request_id: "rc2",
        };
        let SaxoCancelSubmitOutcome::Dispatched { outcome: o2, .. } =
            rt.block_on(oc.cancel_order(&gc2, &creq, &ledger, &clk, dl))?
        else {
            return Err("expected c2".into());
        };
        assert!(
            matches!(o2.as_ref(), SaxoCancelOutcome::Resolved { snapshot } if snapshot.status == SaxoOrderStatus::Filled && snapshot.fill_price == Some(dec("34.5")?))
        );
        Ok(())
    }

    #[test]
    fn write_401_html_refreshes_token_without_retrying_order() -> TestResult {
        let srv = LoopbackServer::start(vec![
            MockResponse::text(401, "text/html", b"<html>Unauthorized</html>".to_vec()),
            MockResponse::json(200, r#"{"access_token":"after-401-tok","expires_in":1200}"#),
        ])?;
        let (oc, ledger, clk, dl, rt, pol) = (
            SaxoOrderClient::new(demo_cfg(&srv.origin))?,
            MemLedger::new(1),
            clock_at(NOW_SECS)?,
            deadline_5s()?,
            runtime()?,
            policy()?,
        );
        let fx = SaxoNewOrderRequest {
            symbol: "EURUSD".to_owned(),
            market: SaxoMarket::Fx,
            side: OrderSide::Sell,
            order_type: SaxoOrderType::Market,
            quantity: 1000,
            price: None,
            stop_price: None,
            duration: SaxoDurationType::Ioc,
            expire_at: None,
            client_key: Some("fx-401".to_owned()),
            reference_price: Some(dec("1.10")?),
        };
        let ik = intent("fx1", "EURUSD", OrderSide::Sell);
        let ap = approval(&ik, saxo_order_fingerprint(&ik, &fx)?, "fx")?;
        let g = SaxoWriteGuard {
            policy: &pol,
            approval: &ap,
            intent_key: &ik,
            request_id: "rfx",
        };
        let SaxoOrderSubmitOutcome::Dispatched { outcome, .. } =
            rt.block_on(oc.submit_order(&g, &fx, &ledger, &clk, dl))?
        else {
            return Err("expected fx dispatched".into());
        };
        assert!(matches!(
            outcome.as_ref(),
            SaxoOrderDispatchOutcome::Rejected {
                failure: SaxoWriteFailure::Definitive {
                    kind: SaxoRejectKind::TokenExpired,
                    ..
                }
            }
        ));
        assert_eq!(srv.requests().len(), 2);
        assert_eq!(
            oc.token_state()
                .map(|t| t.access_token.expose().clone())
                .as_deref(),
            Some("after-401-tok")
        );
        Ok(())
    }
}
