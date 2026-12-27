//! Core Invariants #1 and #2: `kb_kr_partial_cancel_unverified` contract code + post-claim race guard.
use quantus_connector::{
    kb_cancel_fingerprint, CancelLedgerPort, CancelLinkState, KbCancelDispatchOutcome,
    KbCancelOrderRequest, KbCancelSubmitOutcome, KbOrderClient, KbUsVenue, KbWriteGuard,
    LedgerState, Market, Mode, OrderSide, KB_KR_PARTIAL_CANCEL_FORBIDDEN,
    KB_KR_PARTIAL_CANCEL_UNVERIFIED,
};
use serde_json::json;

use crate::fixtures::{
    kr_list, us_list, DayOrders, KrCancelAck, KrDayOrder, UsDayOrder, UsOrderAck,
};
use crate::server::pg_ledger::PgFaithfulTestLedger;
use crate::server::{
    approval, clock, deadline, intent_key, kb_flag_b, kb_http, kb_ok, kr_write_cfg, policy, qty,
    runtime, scope, us_write_cfg, MockKbOrderServer, MockReply, TestResult, TEST_ACCOUNT,
};

fn ssqm2341_row<'a>(
    id: &'a str,
    quantity: &'a str,
    filled: &'a str,
    remaining: &'a str,
) -> DayOrders<KrDayOrder<'a>> {
    kr_list(vec![KrDayOrder::parent(id, quantity, filled, remaining)])
}

fn spqm2204_row<'a>(
    id: &'a str,
    quantity: &'a str,
    filled: &'a str,
    remaining: &'a str,
    price: &'a str,
) -> DayOrders<UsDayOrder<'a>> {
    us_list(vec![UsDayOrder::parent(
        id, quantity, filled, remaining, price,
    )])
}

#[test]
fn kr_cancel_unverified_preflight_records_exact_not_sent_code() -> TestResult {
    let (rt, (clk, now), dl) = (runtime()?, clock()?, deadline()?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;
    let orig_key = intent_key("005930", OrderSide::Buy, 1);
    ledger.seed_accepted(&orig_key, "0008901", "3", "KRW", now)?;

    let sc = scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, now)?;

    for (idx, fault) in [
        kb_flag_b("9999", json!({})),
        kb_http(500, r#"{"error":"upstream"}"#),
        MockReply::DropTcp,
    ]
    .into_iter()
    .enumerate()
    {
        let srv = MockKbOrderServer::start(vec![fault])?;
        let client = KbOrderClient::new(kr_write_cfg(&srv.origin))?;
        let cancel_key = intent_key("005930", OrderSide::Buy, 10 + u32::try_from(idx)?);
        let req = KbCancelOrderRequest::new(orig_key.clone(), "005930", "0008901", qty("3")?);
        let fp = kb_cancel_fingerprint(&sc, &cancel_key, &req, None)?;
        let appr = approval(&cancel_key, fp, 1, now);
        let guard = KbWriteGuard {
            policy: &pol,
            approval: &appr,
            intent_key: &cancel_key,
            scope: &sc,
        };
        let outcome = rt.block_on(client.cancel_order(&guard, &req, &ledger, &clk, dl))?;
        assert!(matches!(
            outcome,
            KbCancelSubmitOutcome::Dispatched {
                outcome: KbCancelDispatchOutcome::NotSent { ref reason },
                record: Some(ref record),
                ..
            } if reason == KB_KR_PARTIAL_CANCEL_UNVERIFIED
                && matches!(record.state, LedgerState::NotSent { .. })
        ));
        let link = rt
            .block_on(ledger.load_cancel_link(&cancel_key))?
            .ok_or("missing cancelled link")?;
        assert_eq!(link.link_state, CancelLinkState::VoidNotSent);
        assert_eq!(link.lease_until, None);
        let reqs = srv.finish()?;
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs.first().and_then(|r| r.tr()), Some("ssqm2341"));
        assert!(reqs.iter().all(|r| r.tr() != Some("ssam1806")));
    }
    assert_eq!(ledger.claim_calls(), 0);
    Ok(())
}

#[test]
fn kr_cancel_post_claim_race_partial_fill_blocks_ssam1806_and_finalizes_not_sent() -> TestResult {
    let (rt, (clk, now), dl) = (runtime()?, clock()?, deadline()?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;
    let orig_key = intent_key("005930", OrderSide::Buy, 1);
    ledger.seed_accepted(&orig_key, "0008901", "3", "KRW", now)?;

    // 1st SSQM2341 (pre-claim): filled=0, remaining=3 -> passes pre-claim, enters claim_kb_intent.
    // 2nd SSQM2341 (post-claim, pre-ssam1806): race partial fill injected (filled=1, remaining=2)!
    let srv = MockKbOrderServer::start(vec![
        kb_ok(ssqm2341_row("0008901", "3", "0", "3")),
        kb_ok(ssqm2341_row("0008901", "3", "1", "2")),
    ])?;
    let client = KbOrderClient::new(kr_write_cfg(&srv.origin))?;
    let sc = scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, now)?;
    let cancel_key = intent_key("005930", OrderSide::Buy, 20);
    let req = KbCancelOrderRequest::new(orig_key, "005930", "0008901", qty("3")?);
    let fp = kb_cancel_fingerprint(&sc, &cancel_key, &req, None)?;
    let appr = approval(&cancel_key, fp, 1, now);
    let guard = KbWriteGuard {
        policy: &pol,
        approval: &appr,
        intent_key: &cancel_key,
        scope: &sc,
    };

    let out = rt.block_on(client.cancel_order(&guard, &req, &ledger, &clk, dl))?;
    assert!(matches!(
        out,
        KbCancelSubmitOutcome::Dispatched {
            outcome: KbCancelDispatchOutcome::NotSent { ref reason },
            record: Some(ref rec),
            ..
        } if reason == KB_KR_PARTIAL_CANCEL_FORBIDDEN
            && matches!(rec.state, LedgerState::NotSent { ref reason, .. } if reason == KB_KR_PARTIAL_CANCEL_FORBIDDEN)
    ));
    assert_eq!(ledger.claim_calls(), 0);
    assert_eq!(ledger.unresolved_unknown_count(TEST_ACCOUNT), 0);

    // Replaying same cancel intent returns AlreadyRecorded with 0 HTTP.
    let replay = rt.block_on(client.cancel_order(&guard, &req, &ledger, &clk, dl))?;
    assert!(matches!(
        replay,
        KbCancelSubmitOutcome::AlreadyRecorded { .. }
    ));

    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs.first().and_then(|r| r.tr()), Some("ssqm2341"));
    assert_eq!(reqs.get(1).and_then(|r| r.tr()), Some("ssqm2341"));
    assert_eq!(
        reqs.iter().filter(|r| r.tr() == Some("ssam1806")).count(),
        0
    );
    Ok(())
}

#[test]
fn kr_cancel_post_claim_race_unknown_blocks_ssam1806_and_finalizes_not_sent() -> TestResult {
    let (rt, (clk, now), dl) = (runtime()?, clock()?, deadline()?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;
    let orig_key = intent_key("005930", OrderSide::Buy, 1);
    ledger.seed_accepted(&orig_key, "0008901", "3", "KRW", now)?;

    // 1st SSQM2341 passes pre-claim; 2nd SSQM2341 (post-claim, pre-ssam1806) fails with Unknown!
    let srv = MockKbOrderServer::start(vec![
        kb_ok(ssqm2341_row("0008901", "3", "0", "3")),
        kb_flag_b("9999", json!({})),
    ])?;
    let client = KbOrderClient::new(kr_write_cfg(&srv.origin))?;
    let sc = scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, now)?;
    let cancel_key = intent_key("005930", OrderSide::Buy, 21);
    let req = KbCancelOrderRequest::new(orig_key, "005930", "0008901", qty("3")?);
    let fp = kb_cancel_fingerprint(&sc, &cancel_key, &req, None)?;
    let appr = approval(&cancel_key, fp, 1, now);
    let guard = KbWriteGuard {
        policy: &pol,
        approval: &appr,
        intent_key: &cancel_key,
        scope: &sc,
    };

    let out = rt.block_on(client.cancel_order(&guard, &req, &ledger, &clk, dl))?;
    assert!(matches!(
        out,
        KbCancelSubmitOutcome::Dispatched {
            outcome: KbCancelDispatchOutcome::NotSent { ref reason },
            record: Some(ref rec),
            ..
        } if reason == KB_KR_PARTIAL_CANCEL_UNVERIFIED
            && matches!(rec.state, LedgerState::NotSent { ref reason, .. } if reason == KB_KR_PARTIAL_CANCEL_UNVERIFIED)
    ));
    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs.iter().filter(|r| r.tr() == Some("ssam1806")).count(),
        0
    );
    Ok(())
}

#[test]
fn kr_cancel_happy_path_sends_single_ssam1806_after_reverify() -> TestResult {
    let (rt, (clk, now), dl) = (runtime()?, clock()?, deadline()?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;
    let kr_orig = intent_key("005930", OrderSide::Buy, 1);
    ledger.seed_accepted(&kr_orig, "0008901", "3", "KRW", now)?;

    let srv_kr = MockKbOrderServer::start(vec![
        kb_ok(ssqm2341_row("0008901", "3", "0", "3")),
        kb_ok(ssqm2341_row("0008901", "3", "0", "3")),
        kb_ok(KrCancelAck::new("0008901", "0008902")),
    ])?;
    let kr_client = KbOrderClient::new(kr_write_cfg(&srv_kr.origin))?;
    let sc_kr = scope(Market::Kr, Mode::Demo);
    let pol_kr = policy(Market::Kr, Mode::Demo, 1, now)?;
    let kr_cancel_key = intent_key("005930", OrderSide::Buy, 30);
    let kr_req = KbCancelOrderRequest::new(kr_orig, "005930", "0008901", qty("3")?);
    let fp_kr = kb_cancel_fingerprint(&sc_kr, &kr_cancel_key, &kr_req, None)?;
    let appr_kr = approval(&kr_cancel_key, fp_kr, 1, now);
    let g_kr = KbWriteGuard {
        policy: &pol_kr,
        approval: &appr_kr,
        intent_key: &kr_cancel_key,
        scope: &sc_kr,
    };
    let kr_out = rt.block_on(kr_client.cancel_order(&g_kr, &kr_req, &ledger, &clk, dl))?;
    assert!(matches!(
        kr_out,
        KbCancelSubmitOutcome::Dispatched {
            outcome: KbCancelDispatchOutcome::CancelPendingReconcile {
                ref original_order_id,
                ref cancel_order_id,
                ..
            },
            record: Some(ref rec),
            ..
        } if original_order_id == "0008901"
            && cancel_order_id == "0008902"
            && rec.client_order_id.starts_with("kb-cxl-")
            && matches!(rec.state, LedgerState::Accepted { ref vendor_id, .. } if vendor_id == "cancel:0008902")
    ));
    assert_eq!(ledger.unresolved_unknown_count(TEST_ACCOUNT), 0);
    let kr_reqs = srv_kr.finish()?;
    assert_eq!(kr_reqs.len(), 3);
    let r2 = kr_reqs.get(2).ok_or("missing ssam1806 req")?;
    assert_eq!(r2.tr(), Some("ssam1806"));
    assert_eq!(
        r2.json_body()?.get("dataBody"),
        Some(
            &json!({"is_cd": "005930", "ordr_q": "3", "crct_clsf": "1", "orgn_ordr_no": "0008901"})
        )
    );
    Ok(())
}

#[test]
fn us_cancel_happy_path_sends_single_skam2102_after_reverify() -> TestResult {
    let (rt, (clk, now), dl) = (runtime()?, clock()?, deadline()?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;
    let us_orig = intent_key("AAPL", OrderSide::Buy, 2);
    ledger.seed_accepted(&us_orig, "0009010", "2", "USD", now)?;
    let srv_us = MockKbOrderServer::start(vec![
        kb_ok(spqm2204_row(
            "0009010",
            "2.000000",
            "0.000000",
            "2.000000",
            "190.250000",
        )),
        kb_ok(spqm2204_row(
            "0009010",
            "2.000000",
            "0.000000",
            "2.000000",
            "190.250000",
        )),
        kb_ok(UsOrderAck { ordr_no: "0009011" }),
    ])?;
    let us_client = KbOrderClient::new(us_write_cfg(&srv_us.origin, false))?;
    let sc_us = scope(Market::Us, Mode::Demo);
    let pol_us = policy(Market::Us, Mode::Demo, 1, now)?;
    let us_cancel_key = intent_key("AAPL", OrderSide::Buy, 31);
    let us_req = KbCancelOrderRequest::new(us_orig, "AAPL", "0009010", qty("2")?)
        .with_us_venue(KbUsVenue::Nasdaq);
    let fp_us = kb_cancel_fingerprint(&sc_us, &us_cancel_key, &us_req, Some(KbUsVenue::Nasdaq))?;
    let appr_us = approval(&us_cancel_key, fp_us, 1, now);
    let g_us = KbWriteGuard {
        policy: &pol_us,
        approval: &appr_us,
        intent_key: &us_cancel_key,
        scope: &sc_us,
    };
    let us_out = rt.block_on(us_client.cancel_order(&g_us, &us_req, &ledger, &clk, dl))?;
    assert!(matches!(
        us_out,
        KbCancelSubmitOutcome::Dispatched {
            outcome: KbCancelDispatchOutcome::CancelPendingReconcile { ref cancel_order_id, .. },
            record: Some(ref rec),
            ..
        } if cancel_order_id == "0009011"
            && rec.client_order_id.starts_with("kb-cxl-")
            && matches!(rec.state, LedgerState::Accepted { ref vendor_id, .. } if vendor_id == "cancel:0009011")
    ));
    assert_eq!(ledger.unresolved_unknown_count(TEST_ACCOUNT), 0);
    let us_reqs = srv_us.finish()?;
    assert_eq!(us_reqs.len(), 3);
    let r2 = us_reqs.get(2).ok_or("missing skam2102 req")?;
    assert_eq!(r2.tr(), Some("skam2102"));
    assert_eq!(
        r2.json_body()?.get("dataBody"),
        Some(&json!({
            "crct_cncl_clsf": "2", "is_cd": "AAPL",
            "orgn_ordr_no": "0009010", "frgn_ordr_prc_p4": "190.25"
        }))
    );
    Ok(())
}

#[test]
fn us_cancel_rejects_spqm2204_unknown_conservation_violation_zero_skam2102() -> TestResult {
    let (rt, (clk, now), dl) = (runtime()?, clock()?, deadline()?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;
    let us_orig = intent_key("AAPL", OrderSide::Buy, 3);
    ledger.seed_accepted(&us_orig, "0009020", "3", "USD", now)?;

    // Ordered 3, filled 1, remaining 1, confirmed_cancelled 0 -> conservation broken -> Unknown!
    let srv = MockKbOrderServer::start(vec![kb_ok(spqm2204_row(
        "0009020",
        "3.000000",
        "1.000000",
        "1.000000",
        "190.250000",
    ))])?;
    let client = KbOrderClient::new(us_write_cfg(&srv.origin, false))?;
    let sc = scope(Market::Us, Mode::Demo);
    let pol = policy(Market::Us, Mode::Demo, 1, now)?;
    let cancel_key = intent_key("AAPL", OrderSide::Buy, 32);
    let req = KbCancelOrderRequest::new(us_orig, "AAPL", "0009020", qty("1")?)
        .with_us_venue(KbUsVenue::Nasdaq);
    let fp = kb_cancel_fingerprint(&sc, &cancel_key, &req, Some(KbUsVenue::Nasdaq))?;
    let appr = approval(&cancel_key, fp, 1, now);
    let guard = KbWriteGuard {
        policy: &pol,
        approval: &appr,
        intent_key: &cancel_key,
        scope: &sc,
    };
    let outcome = rt.block_on(client.cancel_order(&guard, &req, &ledger, &clk, dl))?;
    assert!(matches!(
        outcome,
        KbCancelSubmitOutcome::Dispatched {
            outcome: KbCancelDispatchOutcome::NotSent { ref reason },
            record: Some(ref record),
            ..
        } if reason == "kb_us_cancel_order_state_unverified"
            && matches!(record.state, LedgerState::NotSent { .. })
    ));
    assert_eq!(ledger.claim_calls(), 0);
    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs.first().and_then(|r| r.tr()), Some("spqm2204"));
    assert_eq!(
        reqs.iter().filter(|r| r.tr() == Some("skam2102")).count(),
        0
    );
    Ok(())
}
