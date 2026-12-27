use quantus_connector::{
    kb_order_fingerprint, KbNewOrderRequest, KbOrderClient, KbOrderDispatchOutcome, KbOrderError,
    KbOrderSubmitOutcome, KbUsVenue, KbWriteGuard, LedgerState, Market, Mode, OrderSide,
    KB_US_INTEGRATED_MARGIN_UNSUPPORTED,
};
use serde_json::json;

use crate::fixtures::{KrOrderAck, UsOrderAck};
use crate::server::pg_ledger::{PgFaithfulTestLedger, ERR_ACCOUNT_FROZEN_UNKNOWN};
use crate::server::{
    approval, clock, deadline, intent_key, kb_flag_b, kb_http, kb_ok, kr_write_cfg, policy, price,
    qty, runtime, scope, us_write_cfg, MockKbOrderServer, MockReply, TestResult, TEST_ACCOUNT,
    TEST_APP_KEY, TEST_TOKEN,
};

#[test]
fn kr_buy_0008901_idempotency_conflict_and_wire_headers() -> TestResult {
    let (rt, (clk, now), dl) = (runtime()?, clock()?, deadline()?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;
    let srv = MockKbOrderServer::start(vec![kb_ok(KrOrderAck::new("0008901", "0000000002"))])?;
    let client = KbOrderClient::new(kr_write_cfg(&srv.origin))?;
    let sc = scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, now)?;

    let k_buy = intent_key("005930", OrderSide::Buy, 1);
    let buy_req =
        KbNewOrderRequest::limit("005930", OrderSide::Buy, qty("2")?, price("70000", "KRW")?);
    let appr_buy = approval(
        &k_buy,
        kb_order_fingerprint(&sc, &k_buy, &buy_req, None)?,
        1,
        now,
    );
    let g_buy = KbWriteGuard {
        policy: &pol,
        approval: &appr_buy,
        intent_key: &k_buy,
        scope: &sc,
    };
    let out1 = rt.block_on(client.submit_order(&g_buy, &buy_req, &ledger, &clk, dl))?;
    assert!(matches!(
        out1,
        KbOrderSubmitOutcome::Dispatched {
            outcome: KbOrderDispatchOutcome::Accepted(ref r),
            ..
        } if r.order_id == "0008901"
    ));
    let out1_again = rt.block_on(client.submit_order(&g_buy, &buy_req, &ledger, &clk, dl))?;
    assert!(matches!(
        out1_again,
        KbOrderSubmitOutcome::AlreadyRecorded { .. }
    ));

    let mutated =
        KbNewOrderRequest::limit("005930", OrderSide::Buy, qty("5")?, price("70000", "KRW")?);
    let appr_mut = approval(
        &k_buy,
        kb_order_fingerprint(&sc, &k_buy, &mutated, None)?,
        1,
        now,
    );
    let g_mut = KbWriteGuard {
        approval: &appr_mut,
        ..g_buy
    };
    assert!(matches!(
        rt.block_on(client.submit_order(&g_mut, &mutated, &ledger, &clk, dl)),
        Err(KbOrderError::Conflict(_))
    ));

    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 1);
    let r0 = reqs.first().ok_or("missing kr buy req")?;
    assert_eq!(r0.method, "POST");
    assert_eq!(r0.tr(), Some("ssam1802"));
    assert_eq!(r0.header("appkey"), Some(TEST_APP_KEY));
    assert_eq!(
        r0.header("authorization"),
        Some(format!("bearer {TEST_TOKEN}").as_str())
    );
    assert_eq!(
        r0.json_body()?.pointer("/dataBody/sor_ordr_ccd"),
        Some(&json!("K"))
    );
    Ok(())
}

#[test]
fn kr_sell_1853_process_flag_b_isolates_unknown_and_freezes_account() -> TestResult {
    let (rt, (clk, now), dl) = (runtime()?, clock()?, deadline()?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;
    let srv = MockKbOrderServer::start(vec![kb_flag_b(
        "1853",
        json!({"ordr_no": "0000000000", "o_msg": "제권리 수량이 없습니다."}),
    )])?;
    let client = KbOrderClient::new(kr_write_cfg(&srv.origin))?;
    let sc = scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, now)?;
    let sell_req =
        KbNewOrderRequest::limit("005930", OrderSide::Sell, qty("1")?, price("70000", "KRW")?);

    let k1 = intent_key("005930", OrderSide::Sell, 2);
    let appr1 = approval(
        &k1,
        kb_order_fingerprint(&sc, &k1, &sell_req, None)?,
        1,
        now,
    );
    let g1 = KbWriteGuard {
        policy: &pol,
        approval: &appr1,
        intent_key: &k1,
        scope: &sc,
    };
    let out1 = rt.block_on(client.submit_order(&g1, &sell_req, &ledger, &clk, dl))?;
    assert!(matches!(
        out1,
        KbOrderSubmitOutcome::Dispatched {
            outcome: KbOrderDispatchOutcome::Unknown { ref reason },
            record: Some(ref rec),
            ..
        } if reason == "kb_process_flag_b_unverified"
            && matches!(rec.state, LedgerState::Unknown { .. })
    ));
    assert_eq!(ledger.unresolved_unknown_count(TEST_ACCOUNT), 1);

    let k2 = intent_key("005930", OrderSide::Sell, 3);
    let appr2 = approval(
        &k2,
        kb_order_fingerprint(&sc, &k2, &sell_req, None)?,
        1,
        now,
    );
    let g2 = KbWriteGuard {
        policy: &pol,
        approval: &appr2,
        intent_key: &k2,
        scope: &sc,
    };
    assert_eq!(
        rt.block_on(client.submit_order(&g2, &sell_req, &ledger, &clk, dl)),
        Err(KbOrderError::LedgerUnavailable {
            reason: ERR_ACCOUNT_FROZEN_UNKNOWN.to_owned()
        })
    );
    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs.first().and_then(|r| r.tr()), Some("ssam1801"));
    Ok(())
}

#[test]
fn kr_ambiguous_flag_b_401_redirect_and_drop_tcp_freeze_unknown() -> TestResult {
    let (rt, (clk, now), dl) = (runtime()?, clock()?, deadline()?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;
    let srv = MockKbOrderServer::start(vec![
        kb_flag_b("1853", json!({"ordr_no": "0000000000", "o_msg": "buy"})),
        kb_http(401, r#"{"error":"unauthorized"}"#),
        MockReply::Redirect {
            status: 302,
            location: "http://127.0.0.1:1/nope".to_owned(),
        },
        MockReply::DropTcp,
    ])?;
    let client = KbOrderClient::new(kr_write_cfg(&srv.origin))?;
    let sc = scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, now)?;
    let req = KbNewOrderRequest::limit("005930", OrderSide::Buy, qty("1")?, price("70000", "KRW")?);

    for (seq, expected_prefix) in [
        (4_u32, "kb_process_flag_b"),
        (5_u32, "kb_http_status_401"),
        (6_u32, "kb_redirect_forbidden"),
        (7_u32, "http_transport_error"),
    ] {
        let k = intent_key("005930", OrderSide::Buy, seq);
        let appr = approval(&k, kb_order_fingerprint(&sc, &k, &req, None)?, 1, now);
        let g = KbWriteGuard {
            policy: &pol,
            approval: &appr,
            intent_key: &k,
            scope: &sc,
        };
        let out = rt.block_on(client.submit_order(&g, &req, &ledger, &clk, dl))?;
        assert!(matches!(
            out,
            KbOrderSubmitOutcome::Dispatched {
                outcome: KbOrderDispatchOutcome::Unknown { ref reason },
                ..
            } if reason.starts_with(expected_prefix)
        ));
        assert!(matches!(
            ledger.record_for(&k).map(|r| r.state),
            Some(LedgerState::Unknown { .. })
        ));
        if seq == 4 {
            let blocked_k = intent_key("005930", OrderSide::Buy, 99);
            let blocked_appr = approval(
                &blocked_k,
                kb_order_fingerprint(&sc, &blocked_k, &req, None)?,
                1,
                now,
            );
            let bg = KbWriteGuard {
                policy: &pol,
                approval: &blocked_appr,
                intent_key: &blocked_k,
                scope: &sc,
            };
            assert_eq!(
                rt.block_on(client.submit_order(&bg, &req, &ledger, &clk, dl)),
                Err(KbOrderError::LedgerUnavailable {
                    reason: ERR_ACCOUNT_FROZEN_UNKNOWN.to_owned()
                })
            );
        }
        ledger.resolve_unknown(&k, "confirmed_not_sent")?;
    }
    assert_eq!(srv.finish()?.len(), 4);
    Ok(())
}

#[test]
fn us_skam2101_blocks_integrated_margin_unsupported_and_maps_venues() -> TestResult {
    let (rt, (clk, now), dl) = (runtime()?, clock()?, deadline()?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;

    let srv_locked = MockKbOrderServer::start(Vec::new())?;
    let locked_client = KbOrderClient::new(us_write_cfg(&srv_locked.origin, false))?;
    let sc = scope(Market::Us, Mode::Demo);
    let pol = policy(Market::Us, Mode::Demo, 1, now)?;
    let k_us = intent_key("AAPL", OrderSide::Buy, 1);
    let us_req =
        KbNewOrderRequest::limit("AAPL", OrderSide::Buy, qty("1")?, price("190.25", "USD")?)
            .with_us_venue(KbUsVenue::Nasdaq);
    let appr_us = approval(
        &k_us,
        kb_order_fingerprint(&sc, &k_us, &us_req, Some(KbUsVenue::Nasdaq))?,
        1,
        now,
    );
    let guard = KbWriteGuard {
        policy: &pol,
        approval: &appr_us,
        intent_key: &k_us,
        scope: &sc,
    };
    assert_eq!(
        rt.block_on(locked_client.submit_order(&guard, &us_req, &ledger, &clk, dl)),
        Err(KbOrderError::PreSendRejected {
            reason: KB_US_INTEGRATED_MARGIN_UNSUPPORTED.to_owned()
        })
    );
    assert_eq!(ledger.claim_calls(), 0);
    assert!(srv_locked.finish()?.is_empty());

    assert_eq!(KbUsVenue::Nasdaq.as_kb_code(), "NAS");
    assert_eq!(KbUsVenue::Nyse.as_kb_code(), "NYS");
    assert_eq!(KbUsVenue::Amex.as_kb_code(), "AMX");

    let srv_ok = MockKbOrderServer::start(vec![kb_ok(UsOrderAck { ordr_no: "0009003" })])?;
    let ok_client = KbOrderClient::new(us_write_cfg(&srv_ok.origin, true))?;
    let bad_p5 = KbNewOrderRequest::limit(
        "AAPL",
        OrderSide::Buy,
        qty("1")?,
        price("190.00001", "USD")?,
    )
    .with_us_venue(KbUsVenue::Nasdaq);
    assert!(matches!(
        rt.block_on(ok_client.submit_order(&guard, &bad_p5, &ledger, &clk, dl)),
        Err(KbOrderError::PreSendRejected { ref reason }) if reason == "kb_limit_price_precision_exceeded"
    ));

    let res = rt.block_on(ok_client.submit_order(&guard, &us_req, &ledger, &clk, dl))?;
    assert!(matches!(
        res,
        KbOrderSubmitOutcome::Dispatched {
            outcome: KbOrderDispatchOutcome::Accepted(ref r),
            ..
        } if r.order_id == "0009003"
    ));
    let reqs = srv_ok.finish()?;
    assert_eq!(reqs.len(), 1);
    let r0 = reqs.first().ok_or("missing us order req")?;
    assert_eq!(r0.tr(), Some("skam2101"));
    assert_eq!(
        r0.json_body()?.get("dataBody"),
        Some(&json!({
            "trd_dl_ccd": "02", "is_cd": "AAPL", "frgn_ordr_typ_cd": "2",
            "frgn_ordr_q": "1", "frgn_ordr_prc_p4": "190.25"
        }))
    );
    Ok(())
}
