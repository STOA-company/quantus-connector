use crate::wire_fixtures::{kr_ack, kr_ack_message};
use qb_types::Qty;
use quantus_connector::{
    LedgerState, Market, Mode, NhCancelDispatchOutcome, NhCancelOrderRequest,
    NhCancelSubmitOutcome, NhKrVenue, NhOrderClient, NhOrderDispatchOutcome, NhOrderError,
    NhOrderSubmitOutcome, OrderSide,
};
use serde_json::json;

use crate::server::{
    cancel_approval, deadline, fixed_clock, guard, intent, kr_limit_req, ledger_with_gen, nh_scope,
    order_approval, policy, runtime, unlocked_nh_config, OrderLoopbackServer, TestResult,
    TEST_ACCOUNT_REF,
};

#[test]
fn kr_venue_none_krx_approval_rejected_zero_http_on_nxt_and_unt_clients() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(vec![kr_ack("0006401")?])?;
    let ledger = ledger_with_gen(1)?;
    let (kr_sc, pol) = (
        nh_scope(Market::Kr, Mode::Demo),
        policy(Market::Kr, Mode::Demo, 1, "10000000")?,
    );

    let k1 = intent("005930", OrderSide::Buy, 401);
    let req_none = kr_limit_req(OrderSide::Buy, "2", "72000", None)?;
    let krx_app = order_approval(&kr_sc, &k1, &req_none, 1, now)?;

    let nxt_client =
        NhOrderClient::new(unlocked_nh_config(&srv.origin, false)?.with_kr_venue(NhKrVenue::Nxt))?;
    assert!(matches!(
        rt.block_on(nxt_client.submit_order(
            &guard(&pol, &krx_app, &k1, &kr_sc),
            &req_none,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(NhOrderError::PreSendRejected { ref reason }) if reason == "nh_kr_venue_approval_mismatch"
    ));

    let unt_client =
        NhOrderClient::new(unlocked_nh_config(&srv.origin, false)?.with_kr_venue(NhKrVenue::Unt))?;
    assert!(matches!(
        rt.block_on(unt_client.submit_order(
            &guard(&pol, &krx_app, &k1, &kr_sc),
            &req_none,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(NhOrderError::PreSendRejected { ref reason }) if reason == "nh_kr_venue_approval_mismatch"
    ));
    assert_eq!((ledger.claim_calls(), srv.seen_count()?), (0, 0));

    let req_nxt = kr_limit_req(OrderSide::Buy, "2", "72000", Some(NhKrVenue::Nxt))?;
    let nxt_app = order_approval(&kr_sc, &k1, &req_nxt, 1, now)?;
    let ok = rt.block_on(nxt_client.submit_order(
        &guard(&pol, &nxt_app, &k1, &kr_sc),
        &req_nxt,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        ok,
        NhOrderSubmitOutcome::Dispatched {
            outcome: NhOrderDispatchOutcome::Accepted(_),
            ..
        }
    ));
    let seen = srv.finish()?;
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen.first()
            .ok_or("missing")?
            .json_body()?
            .pointer("/Input_0/rmt_mkt_cd"),
        Some(&json!("NXT"))
    );
    Ok(())
}

#[test]
fn rsp_cd_00000_with_positive_order_no_and_fail_msg_isolated_as_unknown() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(vec![
        kr_ack_message("00000", "0009876", "주문 처리 실패", None)?,
        kr_ack_message("00000", "0009877", "Order rejected by venue", None)?,
        kr_ack_message("00000", "0009878", "정상처리되었습니다.", Some("취소실패"))?,
    ])?;

    let client = NhOrderClient::new(unlocked_nh_config(&srv.origin, false)?)?;
    let (kr_sc, pol) = (
        nh_scope(Market::Kr, Mode::Demo),
        policy(Market::Kr, Mode::Demo, 1, "10000000")?,
    );
    let req = kr_limit_req(OrderSide::Buy, "2", "72000", Some(NhKrVenue::Krx))?;

    for seq in [501_u32, 502_u32] {
        let ledger = ledger_with_gen(1)?;
        let key = intent("005930", OrderSide::Buy, seq);
        let app = order_approval(&kr_sc, &key, &req, 1, now)?;
        let out = rt.block_on(client.submit_order(
            &guard(&pol, &app, &key, &kr_sc),
            &req,
            &ledger,
            &clock,
            deadline()?,
        ))?;
        assert!(
            matches!(out, NhOrderSubmitOutcome::Dispatched { outcome: NhOrderDispatchOutcome::Unknown { ref reason }, .. } if reason == "nh_write_contradictory_error_message")
        );
        assert!(matches!(
            ledger.record_for(&key).ok_or("missing")?.state,
            LedgerState::Unknown { .. }
        ));
        assert_eq!(ledger.unresolved_unknown_count(TEST_ACCOUNT_REF), 1);
    }

    let cxl_ledger = ledger_with_gen(1)?;
    let k_orig = intent("005930", OrderSide::Buy, 503);
    cxl_ledger.seed_accepted(&k_orig, "mkt:0009800", "2", "KRW", now)?;
    let k_cxl = intent("005930", OrderSide::Buy, 504);
    let c_req = NhCancelOrderRequest {
        order_id: "mkt:0009800".to_owned(),
        symbol: "005930".to_owned(),
        quantity: Qty::parse("2")?,
        original_intent_key: k_orig,
    };
    let c_app = cancel_approval(&kr_sc, &k_cxl, &c_req, 1, now)?;
    let c_out = rt.block_on(client.cancel_order(
        &guard(&pol, &c_app, &k_cxl, &kr_sc),
        &c_req,
        &cxl_ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(
        matches!(c_out, NhCancelSubmitOutcome::Dispatched { outcome: NhCancelDispatchOutcome::Unknown { ref reason }, .. } if reason == "nh_write_contradictory_error_message")
    );
    assert_eq!(cxl_ledger.unresolved_unknown_count(TEST_ACCOUNT_REF), 1);
    assert_eq!(srv.finish()?.len(), 3);
    Ok(())
}
