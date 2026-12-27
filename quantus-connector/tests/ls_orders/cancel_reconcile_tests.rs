use crate::replies::{ack, kr_row, us_row, AckTr};

use qb_types::{Observed, Qty};
use quantus_connector::{
    Broker, IntentKey, LedgerState, LsCancelDispatchOutcome, LsCancelOrderRequest,
    LsCancelSubmitOutcome, LsNewOrderRequest, LsOrderClient, LsOrderDispatchOutcome,
    LsOrderSubmitOutcome, LsReconcileTarget, LsUsVenue, LsWriteGuard, Market, OrderSide,
    PolicySnapshot, ReadOnly, ReconcileStatus, Scope,
};
use serde_json::json;

use crate::harness::{
    broker_and_client, cancel_approval, clock_at, cosaq_page, deadline, intent, kr_limit_req,
    ledger_with_gen, order_approval, policy, runtime, scope, t0425_page, us_limit_req,
    us_page_done, MockLsOrderServer, MockReply, PgFaithfulTestLedger, TestResult, ACCT_REF,
    FIXED_UNIX_SECS, ORD_DT,
};

struct DispatchCtx<'a> {
    rt: &'a tokio::runtime::Runtime,
    cli: &'a LsOrderClient,
    ledger: &'a PgFaithfulTestLedger,
    sc: &'a Scope,
    pol: &'a PolicySnapshot,
}

impl DispatchCtx<'_> {
    fn submit_order(
        &self,
        key: &IntentKey,
        req: &LsNewOrderRequest,
        unix_secs: i64,
    ) -> Result<LsOrderSubmitOutcome, Box<dyn std::error::Error>> {
        let appr = order_approval(self.sc, key, req, None, 1)?;
        let g = LsWriteGuard {
            policy: self.pol,
            approval: &appr,
            intent_key: key,
            scope: self.sc,
            market_reference_price: None,
        };
        Ok(self.rt.block_on(self.cli.submit_order(
            &g,
            req,
            self.ledger,
            &clock_at(unix_secs)?,
            deadline()?,
        ))?)
    }

    fn cancel_order(
        &self,
        key: &IntentKey,
        req: &LsCancelOrderRequest,
        unix_secs: i64,
    ) -> Result<LsCancelSubmitOutcome, Box<dyn std::error::Error>> {
        let appr = cancel_approval(self.sc, key, req, 1)?;
        let g = LsWriteGuard {
            policy: self.pol,
            approval: &appr,
            intent_key: key,
            scope: self.sc,
            market_reference_price: None,
        };
        Ok(self.rt.block_on(self.cli.cancel_order(
            &g,
            req,
            self.ledger,
            &clock_at(unix_secs)?,
            deadline()?,
        ))?)
    }
}

fn assert_unknown_order_reconcile_blocked(
    rt: &tokio::runtime::Runtime,
    broker: &Broker<ReadOnly>,
    sc: &Scope,
    target: &LsReconcileTarget,
    ledger: &PgFaithfulTestLedger,
) -> TestResult {
    let c1 = clock_at(FIXED_UNIX_SECS + 5)?;
    let obs = rt.block_on(broker.ls_reconcile_order(sc, target, ledger, &c1, deadline()?))?;
    assert!(matches!(
        obs,
        Observed::Unknown { ref reason } if reason == "ls_unknown_intent_lacks_vendor_id_linkage"
    ));
    assert_eq!(ledger.save_reconcile_calls(), 0);
    assert!(ledger
        .record_for(&target.intent_key)
        .and_then(|r| r.reconciled)
        .is_none());
    Ok(())
}

#[test]
fn unknown_order_without_vendor_id_blocks_reconcile_with_zero_writes() -> TestResult {
    let submit_srv = MockLsOrderServer::start(vec![MockReply::DropTcp, MockReply::DropTcp])?;
    let (_, cli) = broker_and_client(&submit_srv.origin)?;
    let rt = runtime()?;

    let (kr_ledger, kr_sc, kr_key) = (
        ledger_with_gen(1)?,
        scope(Market::Kr),
        intent("005930", OrderSide::Buy, 101),
    );
    let kr_pol = policy(&kr_sc, "500000", "KRW", 1)?;
    let kr_ctx = DispatchCtx {
        rt: &rt,
        cli: &cli,
        ledger: &kr_ledger,
        sc: &kr_sc,
        pol: &kr_pol,
    };
    let kr_sub = kr_ctx.submit_order(
        &kr_key,
        &kr_limit_req("005930", "5", "72500")?,
        FIXED_UNIX_SECS,
    )?;
    assert!(matches!(
        kr_sub,
        LsOrderSubmitOutcome::Dispatched {
            outcome: LsOrderDispatchOutcome::Unknown { .. },
            ..
        }
    ));

    let (us_ledger, us_sc, us_key) = (
        ledger_with_gen(1)?,
        scope(Market::Us),
        intent("AAPL", OrderSide::Buy, 102),
    );
    let us_pol = policy(&us_sc, "5000", "USD", 1)?;
    let us_ctx = DispatchCtx {
        rt: &rt,
        cli: &cli,
        ledger: &us_ledger,
        sc: &us_sc,
        pol: &us_pol,
    };
    let us_sub = us_ctx.submit_order(
        &us_key,
        &us_limit_req("AAPL", "5", "190.25", Some(ORD_DT))?,
        FIXED_UNIX_SECS,
    )?;
    assert!(matches!(
        us_sub,
        LsOrderSubmitOutcome::Dispatched {
            outcome: LsOrderDispatchOutcome::Unknown { .. },
            ..
        }
    ));
    assert_eq!(submit_srv.finish()?.len(), 2);

    let rec_srv = MockLsOrderServer::start(vec![])?;
    let (broker, _) = broker_and_client(&rec_srv.origin)?;
    let kr_t = LsReconcileTarget::new(kr_key, "9999", "005930");
    let us_t = LsReconcileTarget::new(us_key, "9999", "AAPL")
        .with_ord_dt(ORD_DT)
        .with_us_venue(LsUsVenue::Nasdaq);
    assert_unknown_order_reconcile_blocked(&rt, &broker, &kr_sc, &kr_t, &kr_ledger)?;
    assert_unknown_order_reconcile_blocked(&rt, &broker, &us_sc, &us_t, &us_ledger)?;
    assert_eq!(rec_srv.finish()?.len(), 0);
    Ok(())
}

fn run_kr_normal_cancel_leg(
    rt: &tokio::runtime::Runtime,
    broker: &Broker<ReadOnly>,
    cli: &LsOrderClient,
    ledger: &PgFaithfulTestLedger,
) -> TestResult {
    let (sc, pol) = (
        scope(Market::Kr),
        policy(&scope(Market::Kr), "500000", "KRW", 1)?,
    );
    let ctx = DispatchCtx {
        rt,
        cli,
        ledger,
        sc: &sc,
        pol: &pol,
    };
    let (orig, cxl, next) = (
        intent("005930", OrderSide::Buy, 201),
        intent("005930", OrderSide::Buy, 202),
        intent("005930", OrderSide::Buy, 203),
    );
    drop(ctx.submit_order(
        &orig,
        &kr_limit_req("005930", "5", "72500")?,
        FIXED_UNIX_SECS,
    )?);
    let cxl_req = LsCancelOrderRequest {
        order_id: "0008901".to_owned(),
        symbol: "005930".to_owned(),
        quantity: Qty::parse("5")?,
        us_venue: None,
        ord_dt: None,
        original_intent_key: orig.clone(),
    };
    let cxl_out = ctx.cancel_order(&cxl, &cxl_req, FIXED_UNIX_SECS)?;
    assert!(matches!(
        cxl_out,
        LsCancelSubmitOutcome::Dispatched {
            outcome: LsCancelDispatchOutcome::CancelPendingReconcile { .. },
            record: Some(ref rec),
            ..
        } if rec.client_order_id.starts_with("ls-cxl-")
            && matches!(rec.state, LedgerState::Accepted { ref vendor_id, .. } if vendor_id == "9101")
    ));
    assert_eq!(ledger.unresolved_unknown_count(ACCT_REF), 0);

    let c1 = clock_at(FIXED_UNIX_SECS + 5)?;
    let orig_t = LsReconcileTarget::new(orig, "8901", "005930");
    let cxl_t = LsReconcileTarget::new(cxl, "8901", "005930");
    assert!(matches!(
        rt.block_on(broker.ls_reconcile_order(&sc, &orig_t, ledger, &c1, deadline()?))?,
        Observed::Known(ref s) if s.status == ReconcileStatus::Closed && s.confirmed_cancelled.value() == "5"
    ));
    assert!(matches!(
        rt.block_on(broker.ls_reconcile_order(&sc, &cxl_t, ledger, &c1, deadline()?))?,
        Observed::Known(ref s) if s.status == ReconcileStatus::Closed && s.vendor_id == "8901" && s.cancels.contains_key("9101")
    ));
    let next_out = ctx.submit_order(
        &next,
        &kr_limit_req("005930", "2", "72500")?,
        FIXED_UNIX_SECS + 5,
    )?;
    assert!(matches!(
        next_out,
        LsOrderSubmitOutcome::Dispatched {
            outcome: LsOrderDispatchOutcome::Accepted(ref rec),
            ..
        } if rec.order_id == "8950"
    ));
    Ok(())
}

fn run_us_normal_cancel_leg(
    rt: &tokio::runtime::Runtime,
    broker: &Broker<ReadOnly>,
    cli: &LsOrderClient,
    ledger: &PgFaithfulTestLedger,
) -> TestResult {
    let (sc, pol) = (
        scope(Market::Us),
        policy(&scope(Market::Us), "5000", "USD", 1)?,
    );
    let ctx = DispatchCtx {
        rt,
        cli,
        ledger,
        sc: &sc,
        pol: &pol,
    };
    let (orig, cxl, next) = (
        intent("AAPL", OrderSide::Buy, 204),
        intent("AAPL", OrderSide::Buy, 205),
        intent("AAPL", OrderSide::Buy, 206),
    );
    drop(ctx.submit_order(
        &orig,
        &us_limit_req("AAPL", "4", "190.25", Some(ORD_DT))?,
        FIXED_UNIX_SECS,
    )?);
    let cxl_req = LsCancelOrderRequest {
        order_id: "0007701".to_owned(),
        symbol: "AAPL".to_owned(),
        quantity: Qty::parse("4")?,
        us_venue: Some(LsUsVenue::Nasdaq),
        ord_dt: Some(ORD_DT.to_owned()),
        original_intent_key: orig.clone(),
    };
    drop(ctx.cancel_order(&cxl, &cxl_req, FIXED_UNIX_SECS)?);
    assert_eq!(ledger.unresolved_unknown_count(ACCT_REF), 0);

    let c1 = clock_at(FIXED_UNIX_SECS + 5)?;
    let orig_t = LsReconcileTarget::new(orig, "7701", "AAPL")
        .with_ord_dt(ORD_DT)
        .with_us_venue(LsUsVenue::Nasdaq);
    let cxl_t = LsReconcileTarget::new(cxl, "7701", "AAPL")
        .with_ord_dt(ORD_DT)
        .with_us_venue(LsUsVenue::Nasdaq);
    assert!(matches!(
        rt.block_on(broker.ls_reconcile_order(&sc, &orig_t, ledger, &c1, deadline()?))?,
        Observed::Known(ref s) if s.status == ReconcileStatus::Closed && s.confirmed_cancelled.value() == "4"
    ));
    assert!(matches!(
        rt.block_on(broker.ls_reconcile_order(&sc, &cxl_t, ledger, &c1, deadline()?))?,
        Observed::Known(ref s) if s.status == ReconcileStatus::Closed && s.vendor_id == "7701" && s.cancels.contains_key("7702")
    ));
    let next_out = ctx.submit_order(
        &next,
        &us_limit_req("AAPL", "1", "190.25", Some(ORD_DT))?,
        FIXED_UNIX_SECS + 5,
    )?;
    assert!(matches!(
        next_out,
        LsOrderSubmitOutcome::Dispatched {
            outcome: LsOrderDispatchOutcome::Accepted(ref rec),
            ..
        } if rec.order_id == "7750"
    ));
    Ok(())
}

#[test]
fn normal_cancel_ack_does_not_freeze_and_allows_next_order_kr_and_us() -> TestResult {
    let kr_confirmed = t0425_page(
        "",
        json!([
            (kr_row("8901", "0", "005930", (5, 0, 0, 72500, 0))),
            (kr_row("9101", "8901", "005930", (5, 0, 0, 0, 5)))
        ]),
    );
    let us_open = cosaq_page(json!([(us_row(
        "7701",
        "0",
        ("02", "82", "AAPL", ACCT_REF),
        (4, 0, 4, 0)
    ))]));
    let us_confirmed = cosaq_page(json!([
        (us_row("7701", "0", ("02", "82", "AAPL", ACCT_REF), (4, 0, 0, 0))),
        (us_row("7702", "7701", ("08", "82", "AAPL", ACCT_REF), (4, 0, 0, 4)))
    ]));
    let srv = MockLsOrderServer::start(vec![
        ack(AckTr::KrOrder, "0008901"),
        ack(AckTr::KrCancel, "0009101"),
        us_page_done(kr_confirmed.clone()),
        us_page_done(kr_confirmed),
        ack(AckTr::KrOrder, "0008950"),
        ack(AckTr::UsOrderOrCancel, "0007701"),
        us_page_done(us_open),
        ack(AckTr::UsOrderOrCancel, "0007702"),
        us_page_done(us_confirmed.clone()),
        us_page_done(us_confirmed),
        ack(AckTr::UsOrderOrCancel, "0007750"),
    ])?;
    let ((broker, cli), rt, ledger) = (
        broker_and_client(&srv.origin)?,
        runtime()?,
        ledger_with_gen(1)?,
    );
    run_kr_normal_cancel_leg(&rt, &broker, &cli, &ledger)?;
    run_us_normal_cancel_leg(&rt, &broker, &cli, &ledger)?;
    assert_eq!(srv.finish()?.len(), 11);
    Ok(())
}
