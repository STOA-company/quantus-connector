use crate::replies::{ack, kr_account, AckTr};

use qb_types::{Currency, Price, Qty};
use quantus_connector::{
    LedgerState, LsNewOrderRequest, LsOrderClient, LsOrderDispatchOutcome, LsOrderError,
    LsOrderSubmitOutcome, LsOrderType, LsWriteGuard, Market, Mode, OrderSide,
};
use serde_json::json;

use crate::harness::{
    client, clock, deadline, intent, json_ok, json_status, kr_limit_req, ledger_with_gen,
    order_approval, policy, runtime, scope, us_limit_req, write_cfg, MockLsOrderServer, MockReply,
    PgFaithfulTestLedger, TestResult, ACCT_REF, ERR_ACCOUNT_FROZEN_UNKNOWN,
    ERR_INVALID_UNKNOWN_RESOLUTION, ORD_DT,
};

#[test]
fn safety_locks_generation_and_explicit_ord_dt_block_with_zero_http() -> TestResult {
    let srv = MockLsOrderServer::start(vec![])?;
    let (rt, clk, ledger) = (runtime()?, clock()?, ledger_with_gen(1)?);
    let (kr_sc, req, key) = (
        scope(Market::Kr),
        kr_limit_req("005930", "2", "70000")?,
        intent("005930", OrderSide::Buy, 1),
    );
    let (pol, appr) = (
        policy(&kr_sc, "500000", "KRW", 1)?,
        order_approval(&kr_sc, &key, &req, None, 1)?,
    );
    let guard = LsWriteGuard {
        policy: &pol,
        approval: &appr,
        intent_key: &key,
        scope: &kr_sc,
        market_reference_price: None,
    };

    let c_dry = LsOrderClient::new(write_cfg(&srv.origin).with_dry_run(true))?;
    assert!(matches!(
        rt.block_on(c_dry.submit_order(&guard, &req, &ledger, &clk, deadline()?)),
        Err(LsOrderError::PolicyRejected { ref reason }) if reason == "ls_dry_run_active"
    ));
    let c_unv = LsOrderClient::new(write_cfg(&srv.origin).with_writes_verified(false))?;
    assert!(matches!(
        rt.block_on(c_unv.submit_order(&guard, &req, &ledger, &clk, deadline()?)),
        Err(LsOrderError::PreSendRejected { ref reason }) if reason == "ls_writes_not_verified"
    ));
    let mut live_sc = kr_sc.clone();
    live_sc.mode = Mode::Live;
    let live_g = LsWriteGuard {
        scope: &live_sc,
        ..guard
    };
    assert!(matches!(
        rt.block_on(client(&srv.origin)?.submit_order(&live_g, &req, &ledger, &clk, deadline()?)),
        Err(LsOrderError::PreSendRejected { ref reason }) if reason == "ls_live_mode_forbidden"
    ));

    let (us_sc, us_key) = (scope(Market::Us), intent("AAPL", OrderSide::Buy, 2));
    let (us_pol, us_no_dt, us_ok_req) = (
        policy(&us_sc, "5000", "USD", 1)?,
        us_limit_req("AAPL", "1", "190.25", None)?,
        us_limit_req("AAPL", "1", "190.25", Some(ORD_DT))?,
    );
    assert!(order_approval(&us_sc, &us_key, &us_no_dt, None, 1).is_err());
    let us_appr = order_approval(&us_sc, &us_key, &us_ok_req, None, 1)?;
    let us_g = LsWriteGuard {
        policy: &us_pol,
        approval: &us_appr,
        intent_key: &us_key,
        scope: &us_sc,
        market_reference_price: None,
    };
    assert!(matches!(
        rt.block_on(client(&srv.origin)?.submit_order(&us_g, &us_no_dt, &ledger, &clk, deadline()?)),
        Err(LsOrderError::PreSendRejected { ref reason }) if reason == "ls_us_explicit_ord_dt_required"
    ));
    let us_mkt = LsNewOrderRequest {
        order_type: LsOrderType::Market,
        price: None,
        ..us_limit_req("AAPL", "1", "190.25", Some(ORD_DT))?
    };
    assert!(matches!(
        rt.block_on(client(&srv.origin)?.submit_order(&us_g, &us_mkt, &ledger, &clk, deadline()?)),
        Err(LsOrderError::PreSendRejected { ref reason }) if reason == "ls_us_limit_orders_only"
    ));
    assert_eq!(ledger.claim_calls(), 0);
    assert!(srv.finish()?.is_empty());
    Ok(())
}

#[test]
fn kr_limit_and_market_wire_shapes_and_leading_zero_canonicalization() -> TestResult {
    let srv = MockLsOrderServer::start(vec![
        ack(AckTr::KrOrder, "0008901"),
        ack(AckTr::KrOrder, "0008902"),
    ])?;
    let (rt, clk, ledger, cli) = (
        runtime()?,
        clock()?,
        ledger_with_gen(1)?,
        client(&srv.origin)?,
    );
    let (sc, pol) = (
        scope(Market::Kr),
        policy(&scope(Market::Kr), "500000", "KRW", 1)?,
    );

    let (k1, r1) = (
        intent("005930", OrderSide::Buy, 1),
        kr_limit_req("005930", "3", "72500")?,
    );
    let a1 = order_approval(&sc, &k1, &r1, None, 1)?;
    let g1 = LsWriteGuard {
        policy: &pol,
        approval: &a1,
        intent_key: &k1,
        scope: &sc,
        market_reference_price: None,
    };
    let o1 = rt.block_on(cli.submit_order(&g1, &r1, &ledger, &clk, deadline()?))?;
    assert!(
        matches!(o1, LsOrderSubmitOutcome::Dispatched { outcome: LsOrderDispatchOutcome::Accepted(ref rec), .. } if rec.order_id == "8901")
    );
    assert!(
        matches!(ledger.record_for(&k1).map(|r| r.state), Some(LedgerState::Accepted { ref vendor_id, .. }) if vendor_id == "8901")
    );

    let k2 = intent("005930", OrderSide::Buy, 2);
    let ref_px = Price::parse("73000", Currency::new("KRW")?)?;
    let r2 = LsNewOrderRequest {
        symbol: "005930".to_owned(),
        side: OrderSide::Buy,
        order_type: LsOrderType::Market,
        quantity: Qty::parse("2")?,
        price: None,
        us_venue: None,
        ord_dt: None,
    };
    let a2 = order_approval(&sc, &k2, &r2, Some(&ref_px), 1)?;
    let g2 = LsWriteGuard {
        policy: &pol,
        approval: &a2,
        intent_key: &k2,
        scope: &sc,
        market_reference_price: Some(&ref_px),
    };
    let o2 = rt.block_on(cli.submit_order(&g2, &r2, &ledger, &clk, deadline()?))?;
    assert!(matches!(
        o2,
        LsOrderSubmitOutcome::Dispatched {
            outcome: LsOrderDispatchOutcome::Accepted(_),
            ..
        }
    ));

    let seen = srv.finish()?;
    assert_eq!(seen.len(), 2);
    let mkt = seen.get(1).ok_or("missing kr mkt")?;
    assert_eq!(
        (mkt.method.as_str(), mkt.path.as_str()),
        ("POST", "/stock/order")
    );
    let body = mkt.body_json()?;
    assert_eq!(
        body.pointer("/CSPAT00601InBlock1/OrdprcPtnCode"),
        Some(&json!("03"))
    );
    assert!(body
        .pointer("/CSPAT00601InBlock1/market_reference_price")
        .is_none());
    Ok(())
}

#[test]
fn us_limit_wire_shape_blank_brk_tp_code_and_no_ord_dt_leak() -> TestResult {
    let srv = MockLsOrderServer::start(vec![ack(AckTr::UsOrderOrCancel, "0007701")])?;
    let (rt, clk, ledger, cli) = (
        runtime()?,
        clock()?,
        ledger_with_gen(1)?,
        client(&srv.origin)?,
    );
    let sc = scope(Market::Us);
    let pol = policy(&sc, "5000", "USD", 1)?;
    let key = intent("AAPL", OrderSide::Buy, 3);
    let req = us_limit_req("AAPL", "2", "190.25", Some(ORD_DT))?;
    let appr = order_approval(&sc, &key, &req, None, 1)?;
    let g = LsWriteGuard {
        policy: &pol,
        approval: &appr,
        intent_key: &key,
        scope: &sc,
        market_reference_price: None,
    };
    let out = rt.block_on(cli.submit_order(&g, &req, &ledger, &clk, deadline()?))?;
    assert!(matches!(
        out,
        LsOrderSubmitOutcome::Dispatched {
            outcome: LsOrderDispatchOutcome::Accepted(ref rec),
            ..
        } if rec.order_id == "7701" && rec.ord_dt.as_deref() == Some(ORD_DT)
    ));
    let seen = srv.finish()?;
    let post = seen.first().ok_or("missing us req")?;
    assert_eq!(
        (post.method.as_str(), post.path.as_str()),
        ("POST", "/overseas-stock/order")
    );
    let body = post.body_json()?;
    assert_eq!(
        body.pointer("/COSAT00301InBlock1/BrkTpCode"),
        Some(&json!(""))
    );
    assert_eq!(
        body.pointer("/COSAT00301InBlock1/OrdMktCode"),
        Some(&json!("82"))
    );
    assert!(body.pointer("/COSAT00301InBlock1/OrdDt").is_none());
    assert!(String::from_utf8_lossy(&post.raw_body).contains("\"OvrsOrdPrc\":190.25"));
    Ok(())
}

#[test]
fn single_post_unknown_freezes_account_and_idempotency_conflict() -> TestResult {
    let srv = MockLsOrderServer::start(vec![
        MockReply::DropTcp,
        json_ok(
            r#"{"rsp_cd":"00136","rsp_msg":"not_write_ok","CSPAT00601OutBlock2":{"OrdNo":"9001"}}"#,
        ),
    ])?;
    let (rt, clk, ledger, cli) = (
        runtime()?,
        clock()?,
        ledger_with_gen(1)?,
        client(&srv.origin)?,
    );
    let (sc, pol, r1) = (
        scope(Market::Kr),
        policy(&scope(Market::Kr), "500000", "KRW", 1)?,
        kr_limit_req("005930", "1", "70000")?,
    );
    let k1 = intent("005930", OrderSide::Buy, 10);
    let a1 = order_approval(&sc, &k1, &r1, None, 1)?;
    let g1 = LsWriteGuard {
        policy: &pol,
        approval: &a1,
        intent_key: &k1,
        scope: &sc,
        market_reference_price: None,
    };

    let out1 = rt.block_on(cli.submit_order(&g1, &r1, &ledger, &clk, deadline()?))?;
    assert!(matches!(
        out1,
        LsOrderSubmitOutcome::Dispatched {
            outcome: LsOrderDispatchOutcome::Unknown { .. },
            ..
        }
    ));
    assert_eq!(ledger.unresolved_unknown_count(ACCT_REF), 1);
    assert!(matches!(
        rt.block_on(cli.submit_order(&g1, &r1, &ledger, &clk, deadline()?))?,
        LsOrderSubmitOutcome::AlreadyRecorded { .. }
    ));

    let r1_mod = kr_limit_req("005930", "2", "70000")?;
    let a1_mod = order_approval(&sc, &k1, &r1_mod, None, 1)?;
    let g1_mod = LsWriteGuard {
        approval: &a1_mod,
        ..g1
    };
    assert!(matches!(
        rt.block_on(cli.submit_order(&g1_mod, &r1_mod, &ledger, &clk, deadline()?)),
        Err(LsOrderError::Conflict(_))
    ));

    let k2 = intent("005930", OrderSide::Buy, 11);
    let a2 = order_approval(&sc, &k2, &r1, None, 1)?;
    let g2 = LsWriteGuard {
        approval: &a2,
        intent_key: &k2,
        ..g1
    };
    assert!(matches!(
        rt.block_on(cli.submit_order(&g2, &r1, &ledger, &clk, deadline()?)),
        Err(LsOrderError::LedgerUnavailable { ref reason }) if reason == ERR_ACCOUNT_FROZEN_UNKNOWN
    ));
    let bad_res = ledger.resolve_unknown(&k1, "invalid_kind");
    assert_eq!(
        bad_res.err().map(|e| e.reason),
        Some(ERR_INVALID_UNKNOWN_RESOLUTION.to_owned())
    );
    ledger.resolve_unknown(&k1, "confirmed_not_sent")?;
    assert_eq!(ledger.unresolved_unknown_count(ACCT_REF), 0);

    let out2 = rt.block_on(cli.submit_order(&g2, &r1, &ledger, &clk, deadline()?))?;
    assert!(
        matches!(out2, LsOrderSubmitOutcome::Dispatched { outcome: LsOrderDispatchOutcome::Unknown { ref reason }, .. } if reason == "ls_write_unverified_rsp_cd_00136")
    );
    assert_eq!(srv.finish()?.len(), 2);
    Ok(())
}

#[test]
fn point_of_failure_injection_and_account_verify_preflight() -> TestResult {
    let srv = MockLsOrderServer::start(vec![
        json_status(429, r#"{"rsp_cd":"99999"}"#),
        ack(AckTr::KrOrder, "9009"),
        kr_account("99999999999"),
        kr_account(ACCT_REF),
        ack(AckTr::KrOrder, "5555"),
    ])?;
    let (rt, clk, ledger, cli) = (
        runtime()?,
        clock()?,
        ledger_with_gen(1)?,
        client(&srv.origin)?,
    );
    let (sc, pol, r1) = (
        scope(Market::Kr),
        policy(&scope(Market::Kr), "500000", "KRW", 1)?,
        kr_limit_req("005930", "1", "70000")?,
    );

    let k3 = intent("005930", OrderSide::Buy, 12);
    let a3 = order_approval(&sc, &k3, &r1, None, 1)?;
    let g3 = LsWriteGuard {
        policy: &pol,
        approval: &a3,
        intent_key: &k3,
        scope: &sc,
        market_reference_price: None,
    };
    ledger.inject_fail_next_claim("pg_down");
    assert!(
        matches!(rt.block_on(cli.submit_order(&g3, &r1, &ledger, &clk, deadline()?)), Err(LsOrderError::LedgerUnavailable { ref reason }) if reason == "pg_down")
    );
    let out3 = rt.block_on(cli.submit_order(&g3, &r1, &ledger, &clk, deadline()?))?;
    assert!(matches!(
        out3,
        LsOrderSubmitOutcome::Dispatched {
            outcome: LsOrderDispatchOutcome::Unknown { .. },
            ..
        }
    ));
    ledger.resolve_unknown(&k3, "confirmed_not_sent")?;

    let k4 = intent("005930", OrderSide::Buy, 13);
    let a4 = order_approval(&sc, &k4, &r1, None, 1)?;
    let g4 = LsWriteGuard {
        approval: &a4,
        intent_key: &k4,
        ..g3
    };
    ledger.inject_fail_next_record_outcome("pg_write_err");
    let out4 = rt.block_on(cli.submit_order(&g4, &r1, &ledger, &clk, deadline()?))?;
    assert!(
        matches!(out4, LsOrderSubmitOutcome::Dispatched { outcome: LsOrderDispatchOutcome::Unknown { ref reason }, record: None, .. } if reason.contains("pg_write_err"))
    );

    assert_account_verification(&srv.origin, &rt, &r1, &g4)?;
    assert_eq!(srv.finish()?.len(), 5);
    Ok(())
}

fn assert_account_verification(
    origin: &str,
    rt: &tokio::runtime::Runtime,
    request: &LsNewOrderRequest,
    guard: &LsWriteGuard<'_>,
) -> TestResult {
    let clk = clock()?;
    let v_ledger = PgFaithfulTestLedger::new();
    v_ledger.set_account_generation(ACCT_REF, 1)?;
    let v_cli = LsOrderClient::new(write_cfg(origin).with_verify_account_before_write(true))?;
    assert!(matches!(
        rt.block_on(v_cli.submit_order(guard, request, &v_ledger, &clk, deadline()?))?,
        LsOrderSubmitOutcome::Dispatched {
            outcome: LsOrderDispatchOutcome::NotSent { ref reason }, ..
        } if reason.contains("ls_token_account_mismatch")
    ));
    assert_eq!(v_ledger.claim_calls(), 1);
    assert!(matches!(
        rt.block_on(v_cli.submit_order(guard, request, &v_ledger, &clk, deadline()?))?,
        LsOrderSubmitOutcome::AlreadyRecorded { .. }
    ));
    let k5 = intent("005930", OrderSide::Buy, 14);
    let a5 = order_approval(guard.scope, &k5, request, None, 1)?;
    let g5 = LsWriteGuard {
        intent_key: &k5,
        approval: &a5,
        ..*guard
    };
    let ok = rt.block_on(v_cli.submit_order(&g5, request, &v_ledger, &clk, deadline()?))?;
    assert!(matches!(
        ok,
        LsOrderSubmitOutcome::Dispatched {
            outcome: LsOrderDispatchOutcome::Accepted(_),
            ..
        }
    ));
    Ok(())
}
