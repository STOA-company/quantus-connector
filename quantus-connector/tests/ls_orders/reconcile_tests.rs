use crate::replies::{ack, kr_row, us_row, AckTr};

use qb_types::Observed;
use quantus_connector::{
    Broker, BrokerConfig, LsReconcileTarget, LsUsVenue, LsWriteGuard, Market, OrderSide,
    ReconcileStatus,
};
use serde_json::json;

use crate::harness::{
    broker_and_client, cfg_with_bound, clock_at, cosaq_page, deadline, instant, intent,
    kr_limit_req, ledger_with_gen, order_approval, policy, runtime, scope, t0425_page,
    us_limit_req, us_page_cont, us_page_done, MockLsOrderServer, PgFaithfulTestLedger, TestResult,
    ACCT_REF, FIXED_UNIX_SECS, ORD_DT,
};

fn invariant1_submit_reconcile_replies() -> Vec<crate::harness::MockReply> {
    vec![
        ack(AckTr::KrOrder, "0008901"),
        us_page_done(t0425_page(
            "",
            json!([(kr_row(8901, 0, "005930", (5, 2, 3, 72500, 0)))]),
        )),
        us_page_done(t0425_page(
            "",
            json!([(kr_row("0008901", "0", "005930", (5, 5, 0, 72500, 0)))]),
        )),
        ack(AckTr::UsOrderOrCancel, "0008901"),
        us_page_done(cosaq_page(json!([(us_row(
            8901,
            0,
            ("02", "82", "AAPL", ACCT_REF),
            (4, 1, 3, 0)
        ))]))),
        us_page_done(cosaq_page(json!([(us_row(
            "0008901",
            "0",
            ("02", "82", "AAPL", ACCT_REF),
            (4, 4, 0, 0)
        ))]))),
    ]
}

#[test]
fn invariant1_leading_zero_submit_then_numeric_and_padded_reconcile_zero_conflicts() -> TestResult {
    let srv = MockLsOrderServer::start(invariant1_submit_reconcile_replies())?;
    let ((broker, cli), rt, ledger) = (
        broker_and_client(&srv.origin)?,
        runtime()?,
        ledger_with_gen(1)?,
    );
    let (c0, c1, c2) = (
        clock_at(FIXED_UNIX_SECS)?,
        clock_at(FIXED_UNIX_SECS + 5)?,
        clock_at(FIXED_UNIX_SECS + 10)?,
    );

    let (kr_sc, kr_key, kr_r) = (
        scope(Market::Kr),
        intent("005930", OrderSide::Buy, 60),
        kr_limit_req("005930", "5", "72500")?,
    );
    let (kr_pol, kr_app) = (
        policy(&kr_sc, "500000", "KRW", 1)?,
        order_approval(&kr_sc, &kr_key, &kr_r, None, 1)?,
    );
    let kr_g = LsWriteGuard {
        policy: &kr_pol,
        approval: &kr_app,
        intent_key: &kr_key,
        scope: &kr_sc,
        market_reference_price: None,
    };
    drop(rt.block_on(cli.submit_order(&kr_g, &kr_r, &ledger, &c0, deadline()?))?);
    let kr_t = LsReconcileTarget::new(kr_key, "0008901", "005930");
    assert!(
        matches!(rt.block_on(broker.ls_reconcile_order(&kr_sc, &kr_t, &ledger, &c1, deadline()?))?, Observed::Known(ref s) if s.vendor_id == "8901" && s.cumulative_filled.value() == "2")
    );
    assert!(
        matches!(rt.block_on(broker.ls_reconcile_order(&kr_sc, &kr_t, &ledger, &c2, deadline()?))?, Observed::Known(ref s) if s.vendor_id == "8901" && s.status == ReconcileStatus::Closed)
    );

    let (us_sc, us_key, us_r) = (
        scope(Market::Us),
        intent("AAPL", OrderSide::Buy, 61),
        us_limit_req("AAPL", "4", "190.25", Some(ORD_DT))?,
    );
    let (us_pol, us_app) = (
        policy(&us_sc, "5000", "USD", 1)?,
        order_approval(&us_sc, &us_key, &us_r, None, 1)?,
    );
    let us_g = LsWriteGuard {
        policy: &us_pol,
        approval: &us_app,
        intent_key: &us_key,
        scope: &us_sc,
        market_reference_price: None,
    };
    drop(rt.block_on(cli.submit_order(&us_g, &us_r, &ledger, &c0, deadline()?))?);
    let us_t = LsReconcileTarget::new(us_key, "0008901", "AAPL")
        .with_ord_dt(ORD_DT)
        .with_us_venue(LsUsVenue::Nasdaq);
    assert!(
        matches!(rt.block_on(broker.ls_reconcile_order(&us_sc, &us_t, &ledger, &c1, deadline()?))?, Observed::Known(ref s) if s.vendor_id == "8901" && s.cumulative_filled.value() == "1")
    );
    assert!(
        matches!(rt.block_on(broker.ls_reconcile_order(&us_sc, &us_t, &ledger, &c2, deadline()?))?, Observed::Known(ref s) if s.vendor_id == "8901" && s.status == ReconcileStatus::Closed)
    );
    let seen = srv.finish()?;
    assert_eq!(seen.len(), 6);
    for idx in [4, 5] {
        let req = seen.get(idx).ok_or("missing us reconcile req")?;
        assert_eq!(
            req.body_json()?.pointer("/COSAQ00102InBlock1/OrdDt"),
            Some(&json!(ORD_DT))
        );
    }
    Ok(())
}

#[test]
fn invariant1_preseeded_leading_zero_vendor_id_preserved_across_kr_and_us() -> TestResult {
    let srv = MockLsOrderServer::start(vec![
        us_page_done(t0425_page(
            "",
            json!([(kr_row(8901, 0, "005930", (5, 2, 3, 72500, 0)))]),
        )),
        us_page_done(t0425_page(
            "",
            json!([(kr_row("0008901", "0", "005930", (5, 5, 0, 72500, 0)))]),
        )),
        us_page_done(cosaq_page(json!([(us_row(
            8901,
            0,
            ("02", "82", "AAPL", ACCT_REF),
            (5, 2, 3, 0)
        ))]))),
        us_page_done(cosaq_page(json!([(us_row(
            "0008901",
            "0",
            ("02", "82", "AAPL", ACCT_REF),
            (5, 5, 0, 0)
        ))]))),
    ])?;
    let ((broker, _), rt, ledger) = (
        broker_and_client(&srv.origin)?,
        runtime()?,
        PgFaithfulTestLedger::new(),
    );
    let (kr_key, us_key) = (
        intent("005930", OrderSide::Buy, 70),
        intent("AAPL", OrderSide::Buy, 71),
    );
    ledger.seed_accepted(&kr_key, "0008901", "5", "KRW", instant(FIXED_UNIX_SECS)?)?;
    ledger.seed_accepted(&us_key, "0008901", "5", "USD", instant(FIXED_UNIX_SECS)?)?;

    let (c1, c2) = (
        clock_at(FIXED_UNIX_SECS + 5)?,
        clock_at(FIXED_UNIX_SECS + 10)?,
    );
    let kr_t = LsReconcileTarget::new(kr_key, "8901", "005930");
    assert!(
        matches!(rt.block_on(broker.ls_reconcile_order(&scope(Market::Kr), &kr_t, &ledger, &c1, deadline()?))?, Observed::Known(ref s) if s.vendor_id == "0008901" && s.cumulative_filled.value() == "2")
    );
    assert!(
        matches!(rt.block_on(broker.ls_reconcile_order(&scope(Market::Kr), &kr_t, &ledger, &c2, deadline()?))?, Observed::Known(ref s) if s.vendor_id == "0008901" && s.status == ReconcileStatus::Closed)
    );
    let us_t = LsReconcileTarget::new(us_key, "8901", "AAPL")
        .with_ord_dt(ORD_DT)
        .with_us_venue(LsUsVenue::Nasdaq);
    assert!(
        matches!(rt.block_on(broker.ls_reconcile_order(&scope(Market::Us), &us_t, &ledger, &c1, deadline()?))?, Observed::Known(ref s) if s.vendor_id == "0008901" && s.cumulative_filled.value() == "2")
    );
    assert!(
        matches!(rt.block_on(broker.ls_reconcile_order(&scope(Market::Us), &us_t, &ledger, &c2, deadline()?))?, Observed::Known(ref s) if s.vendor_id == "0008901" && s.status == ReconcileStatus::Closed)
    );
    assert_eq!(srv.finish()?.len(), 4);
    Ok(())
}

#[test]
fn invariant3_reconcile_strict_bound_account_zero_http_and_zero_ledger_writes() -> TestResult {
    let srv = MockLsOrderServer::start(vec![us_page_done(cosaq_page(json!([(us_row(
        "8901",
        "0",
        ("02", "82", "AAPL", "99999999999"),
        (5, 5, 0, 0)
    ))])))])?;
    let (rt, ledger, clk) = (
        runtime()?,
        PgFaithfulTestLedger::new(),
        clock_at(FIXED_UNIX_SECS + 5)?,
    );
    let (kr_key, us_key) = (
        intent("005930", OrderSide::Buy, 80),
        intent("AAPL", OrderSide::Buy, 81),
    );
    ledger.seed_accepted(&kr_key, "8901", "5", "KRW", instant(FIXED_UNIX_SECS)?)?;
    ledger.seed_accepted(&us_key, "8901", "5", "USD", instant(FIXED_UNIX_SECS)?)?;

    let no_bound =
        Broker::read_only(BrokerConfig::new().with_ls(cfg_with_bound(&srv.origin, None)))?;
    let t_kr = LsReconcileTarget::new(kr_key, "8901", "005930");
    let t_us = LsReconcileTarget::new(us_key, "8901", "AAPL")
        .with_ord_dt(ORD_DT)
        .with_us_venue(LsUsVenue::Nasdaq);
    assert!(
        matches!(rt.block_on(no_bound.ls_reconcile_order(&scope(Market::Kr), &t_kr, &ledger, &clk, deadline()?))?, Observed::Unknown { ref reason } if reason == "ls_reconcile_bound_account_missing")
    );
    assert!(
        matches!(rt.block_on(no_bound.ls_reconcile_order(&scope(Market::Us), &t_us, &ledger, &clk, deadline()?))?, Observed::Unknown { ref reason } if reason == "ls_reconcile_bound_account_missing")
    );

    let bad_bound = Broker::read_only(
        BrokerConfig::new().with_ls(cfg_with_bound(&srv.origin, Some("00000000000"))),
    )?;
    assert!(
        matches!(rt.block_on(bad_bound.ls_reconcile_order(&scope(Market::Kr), &t_kr, &ledger, &clk, deadline()?))?, Observed::Unknown { ref reason } if reason == "ls_reconcile_bound_account_mismatch")
    );
    assert!(
        matches!(rt.block_on(bad_bound.ls_reconcile_order(&scope(Market::Us), &t_us, &ledger, &clk, deadline()?))?, Observed::Unknown { ref reason } if reason == "ls_reconcile_bound_account_mismatch")
    );

    let (ok_broker, _) = broker_and_client(&srv.origin)?;
    assert!(
        matches!(rt.block_on(ok_broker.ls_reconcile_order(&scope(Market::Us), &t_us, &ledger, &clk, deadline()?))?, Observed::Unknown { ref reason } if reason == "ls_reconcile_row_account_mismatch")
    );
    assert_eq!(ledger.save_reconcile_calls(), 0);
    assert_eq!(srv.finish()?.len(), 1);
    Ok(())
}

#[test]
fn invariant4_never_fabricates_cancel_qty_without_exchange_proof() -> TestResult {
    let us_parent = json!(us_row(
        "0008901",
        "0",
        ("02", "82", "AAPL", ACCT_REF),
        (5, 2, 0, 0)
    ));
    let us_zero_cnf = json!(us_row(
        "9001",
        "8901",
        ("08", "82", "AAPL", ACCT_REF),
        (3, 0, 0, 0)
    ));
    let srv = MockLsOrderServer::start(vec![
        us_page_done(cosaq_page(json!([us_parent.clone()]))),
        us_page_done(cosaq_page(json!([us_parent, us_zero_cnf]))),
        us_page_done(t0425_page(
            "",
            json!([(kr_row("8905", "0", "005930", (5, 2, 0, 72500, 0)))]),
        )),
    ])?;
    let ((broker, _), rt, ledger, clk) = (
        broker_and_client(&srv.origin)?,
        runtime()?,
        PgFaithfulTestLedger::new(),
        clock_at(FIXED_UNIX_SECS + 5)?,
    );
    let (us_key, kr_key) = (
        intent("AAPL", OrderSide::Buy, 90),
        intent("005930", OrderSide::Buy, 91),
    );
    ledger.seed_accepted(&us_key, "0008901", "5", "USD", instant(FIXED_UNIX_SECS)?)?;
    ledger.seed_accepted(&kr_key, "8905", "5", "KRW", instant(FIXED_UNIX_SECS)?)?;

    let us_t = LsReconcileTarget::new(us_key, "0008901", "AAPL")
        .with_ord_dt(ORD_DT)
        .with_us_venue(LsUsVenue::Nasdaq);
    for _ in 0..2 {
        assert!(matches!(
            rt.block_on(broker.ls_reconcile_order(&scope(Market::Us), &us_t, &ledger, &clk, deadline()?))?,
            Observed::Unknown { ref reason } if reason == "ls_reconcile_unconfirmed_us_cancel_qty"
        ));
    }
    let kr_t = LsReconcileTarget::new(kr_key, "8905", "005930");
    assert!(matches!(
        rt.block_on(broker.ls_reconcile_order(&scope(Market::Kr), &kr_t, &ledger, &clk, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "ls_reconcile_unconfirmed_kr_cancel_qty"
    ));
    assert_eq!(ledger.save_reconcile_calls(), 0);
    assert_eq!(srv.finish()?.len(), 3);
    Ok(())
}

fn require_known<T>(obs: Observed<T>) -> Result<T, Box<dyn std::error::Error>> {
    match obs {
        Observed::Known(v) => Ok(v),
        Observed::Unknown { reason } => Err(format!("unexpected unknown: {reason}").into()),
    }
}

fn deduped_cancel_history() -> Vec<crate::harness::MockReply> {
    let us_p = json!(us_row(
        "0008901",
        "0",
        ("02", "82", "AAPL", ACCT_REF),
        (5, 2, 0, 0)
    ));
    let us_c = json!(us_row(
        "9001",
        "8901",
        ("08", "82", "AAPL", ACCT_REF),
        (3, 0, 0, 3)
    ));
    let us_c_padded = json!(us_row(
        "0009001",
        "0008901",
        ("08", "82", "AAPL", ACCT_REF),
        (3, 0, 0, 3)
    ));
    let kr_p = t0425_page(
        "8905",
        json!([(kr_row("8905", "0", "005930", (5, 2, 0, 72500, 0)))]),
    );
    let kr_c = t0425_page(
        "",
        json!([(kr_row("8906", "8905", "005930", (3, 0, 0, 0, 3)))]),
    );
    vec![
        us_page_cont(cosaq_page(json!([us_p.clone(), us_c.clone()])), "P2"),
        us_page_done(cosaq_page(json!([us_c_padded]))),
        us_page_done(cosaq_page(json!([us_p, us_c]))),
        us_page_cont(kr_p, "KR_P2"),
        us_page_done(kr_c),
    ]
}

#[test]
fn invariant4_deduped_idempotent_cancel_and_save_fault_injection() -> TestResult {
    let srv = MockLsOrderServer::start(deduped_cancel_history())?;
    let ((broker, _), rt, ledger) = (
        broker_and_client(&srv.origin)?,
        runtime()?,
        PgFaithfulTestLedger::new(),
    );
    let (us_key, kr_key) = (
        intent("AAPL", OrderSide::Buy, 92),
        intent("005930", OrderSide::Buy, 93),
    );
    ledger.seed_accepted(&us_key, "0008901", "5", "USD", instant(FIXED_UNIX_SECS)?)?;
    ledger.seed_accepted(&kr_key, "8905", "5", "KRW", instant(FIXED_UNIX_SECS)?)?;
    let (c1, c2) = (
        clock_at(FIXED_UNIX_SECS + 5)?,
        clock_at(FIXED_UNIX_SECS + 15)?,
    );

    let us_t = LsReconcileTarget::new(us_key, "0008901", "AAPL")
        .with_ord_dt(ORD_DT)
        .with_us_venue(LsUsVenue::Nasdaq);
    let snap1 = require_known(rt.block_on(broker.ls_reconcile_order(
        &scope(Market::Us),
        &us_t,
        &ledger,
        &c1,
        deadline()?,
    ))?)?;
    assert_eq!(
        (
            snap1.vendor_id.as_str(),
            snap1.confirmed_cancelled.value().as_str(),
            snap1.cancels.len(),
            snap1.status
        ),
        ("0008901", "3", 1, ReconcileStatus::Closed)
    );
    let snap2 = require_known(rt.block_on(broker.ls_reconcile_order(
        &scope(Market::Us),
        &us_t,
        &ledger,
        &c2,
        deadline()?,
    ))?)?;
    assert_eq!(snap2.cancels, snap1.cancels);

    let kr_t = LsReconcileTarget::new(kr_key.clone(), "8905", "005930");
    ledger.inject_fail_next_save_reconcile("pg_readonly");
    assert!(matches!(
        rt.block_on(broker.ls_reconcile_order(&scope(Market::Kr), &kr_t, &ledger, &c1, deadline()?))?,
        Observed::Unknown { ref reason } if reason.contains("pg_readonly")
    ));
    assert!(ledger
        .record_for(&kr_key)
        .and_then(|r| r.reconciled)
        .is_none());
    assert_eq!(srv.finish()?.len(), 5);
    Ok(())
}
