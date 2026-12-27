use crate::replies::{ack, kr_row, us_row, AckTr};

use qb_types::{Observed, Qty};
use quantus_connector::{
    Broker, CancelLedgerPort, CancelLinkState, IntentKey, LsCancelDispatchOutcome,
    LsCancelOrderRequest, LsCancelSubmitOutcome, LsNewOrderRequest, LsOrderClient, LsOrderError,
    LsOrderSubmitOutcome, LsReconcileTarget, LsUsVenue, LsWriteGuard, Market, OrderSide,
    PolicySnapshot, ReadOnly, ReconcileStatus, Scope,
};
use serde_json::json;

use crate::harness::{
    broker_and_client, cancel_approval, clock_at, cosaq_page, deadline, intent, kr_limit_req,
    ledger_with_gen, order_approval, policy, runtime, scope, t0425_page, us_limit_req,
    us_page_done, MockLsOrderServer, MockReply, PgFaithfulTestLedger, TestResult, ACCT_REF,
    ERR_ACCOUNT_FROZEN_UNKNOWN, ERR_INVALID_STATE_TRANSITION, FIXED_UNIX_SECS, ORD_DT,
};

struct RecoveryCtx<'a> {
    rt: &'a tokio::runtime::Runtime,
    cli: &'a LsOrderClient,
    ledger: &'a PgFaithfulTestLedger,
    sc: &'a Scope,
    pol: &'a PolicySnapshot,
}

impl RecoveryCtx<'_> {
    fn try_order(
        &self,
        key: &IntentKey,
        req: &LsNewOrderRequest,
        unix_secs: i64,
    ) -> Result<Result<LsOrderSubmitOutcome, LsOrderError>, Box<dyn std::error::Error>> {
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
        )))
    }

    fn cancel(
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

    fn assert_frozen_and_unresolvable(
        &self,
        cxl_key: &IntentKey,
        next_key: &IntentKey,
        next_req: &LsNewOrderRequest,
    ) -> TestResult {
        assert_eq!(self.ledger.unresolved_unknown_count(ACCT_REF), 1);
        assert!(matches!(
            self.try_order(next_key, next_req, FIXED_UNIX_SECS + 5)?,
            Err(LsOrderError::LedgerUnavailable { ref reason }) if reason == ERR_ACCOUNT_FROZEN_UNKNOWN
        ));
        assert_eq!(
            self.ledger
                .resolve_unknown(cxl_key, "reconciled_closed")
                .err()
                .map(|e| e.reason),
            Some(ERR_INVALID_STATE_TRANSITION.to_owned())
        );
        Ok(())
    }
}

fn run_kr_unknown_cancel_recovery(
    rt: &tokio::runtime::Runtime,
    broker: &Broker<ReadOnly>,
    cli: &LsOrderClient,
    ledger: &PgFaithfulTestLedger,
) -> TestResult {
    let (sc, pol) = (
        scope(Market::Kr),
        policy(&scope(Market::Kr), "500000", "KRW", 1)?,
    );
    let ctx = RecoveryCtx {
        rt,
        cli,
        ledger,
        sc: &sc,
        pol: &pol,
    };
    let (orig, cxl, next) = (
        intent("005930", OrderSide::Buy, 301),
        intent("005930", OrderSide::Buy, 302),
        intent("005930", OrderSide::Buy, 303),
    );
    drop(ctx.try_order(
        &orig,
        &kr_limit_req("005930", "5", "72500")?,
        FIXED_UNIX_SECS,
    )??);

    let cxl_req = LsCancelOrderRequest {
        order_id: "0008901".to_owned(),
        symbol: "005930".to_owned(),
        quantity: Qty::parse("3")?,
        us_venue: None,
        ord_dt: None,
        original_intent_key: orig.clone(),
    };
    assert!(matches!(
        ctx.cancel(&cxl, &cxl_req, FIXED_UNIX_SECS)?,
        LsCancelSubmitOutcome::Dispatched {
            outcome: LsCancelDispatchOutcome::Unknown { .. },
            record: Some(ref rec),
            ..
        } if rec.client_order_id.starts_with("ls-cxl-")
    ));
    let next_req = kr_limit_req("005930", "1", "72500")?;
    ctx.assert_frozen_and_unresolvable(&cxl, &next, &next_req)?;

    let (c1, c2) = (
        clock_at(FIXED_UNIX_SECS + 5)?,
        clock_at(FIXED_UNIX_SECS + 10)?,
    );
    let wrong_t = LsReconcileTarget::new(cxl.clone(), "9999", "005930");
    assert!(matches!(
        rt.block_on(broker.ls_reconcile_order(&sc, &wrong_t, ledger, &c1, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "ls_reconcile_order_id_mismatch"
    ));
    let cxl_t = LsReconcileTarget::new(cxl.clone(), "8901", "005930");
    assert!(matches!(
        rt.block_on(broker.ls_reconcile_order(&sc, &cxl_t, ledger, &c1, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "ls_reconcile_cancel_not_confirmed"
    ));
    assert_eq!(ledger.save_reconcile_calls(), 1);

    let snap1 = rt.block_on(broker.ls_reconcile_order(&sc, &cxl_t, ledger, &c1, deadline()?))?;
    assert!(matches!(
        snap1,
        Observed::Known(ref s)
            if s.status == ReconcileStatus::Closed
                && s.vendor_id == "8901"
                && s.accepted_qty.value() == "5"
                && s.cumulative_filled.value() == "2"
                && s.confirmed_cancelled.value() == "3"
                && s.open_remaining.value() == "0"
                && s.cancels.len() == 1
    ));
    let snap2 = rt.block_on(broker.ls_reconcile_order(&sc, &cxl_t, ledger, &c2, deadline()?))?;
    assert!(matches!(snap2, Observed::Known(ref s) if s.status == ReconcileStatus::Closed));

    let link = rt
        .block_on(ledger.load_cancel_link(&cxl))?
        .ok_or("missing cancel link")?;
    assert_eq!(link.link_state, CancelLinkState::Consumed);
    assert_eq!(link.broker_cancel_id.as_deref(), Some("9101"));
    assert!(ledger.record_for(&cxl).and_then(|r| r.reconciled).is_none());
    assert!(ledger
        .record_for(&orig)
        .and_then(|r| r.reconciled)
        .is_some());
    Ok(())
}

fn run_us_unknown_cancel_recovery(
    rt: &tokio::runtime::Runtime,
    broker: &Broker<ReadOnly>,
    cli: &LsOrderClient,
    ledger: &PgFaithfulTestLedger,
) -> TestResult {
    let (sc, pol) = (
        scope(Market::Us),
        policy(&scope(Market::Us), "5000", "USD", 1)?,
    );
    let ctx = RecoveryCtx {
        rt,
        cli,
        ledger,
        sc: &sc,
        pol: &pol,
    };
    let (orig, cxl, next) = (
        intent("AAPL", OrderSide::Buy, 304),
        intent("AAPL", OrderSide::Buy, 305),
        intent("AAPL", OrderSide::Buy, 306),
    );
    drop(ctx.try_order(
        &orig,
        &us_limit_req("AAPL", "5", "190.25", Some(ORD_DT))?,
        FIXED_UNIX_SECS,
    )??);
    let cxl_req = LsCancelOrderRequest {
        order_id: "0007801".to_owned(),
        symbol: "AAPL".to_owned(),
        quantity: Qty::parse("3")?,
        us_venue: Some(LsUsVenue::Nasdaq),
        ord_dt: Some(ORD_DT.to_owned()),
        original_intent_key: orig.clone(),
    };
    assert!(matches!(
        ctx.cancel(&cxl, &cxl_req, FIXED_UNIX_SECS)?,
        LsCancelSubmitOutcome::Dispatched {
            outcome: LsCancelDispatchOutcome::Unknown { .. },
            ..
        }
    ));
    let next_req = us_limit_req("AAPL", "1", "190.25", Some(ORD_DT))?;
    ctx.assert_frozen_and_unresolvable(&cxl, &next, &next_req)?;

    let c1 = clock_at(FIXED_UNIX_SECS + 5)?;
    let cxl_t = LsReconcileTarget::new(cxl.clone(), "7801", "AAPL")
        .with_ord_dt(ORD_DT)
        .with_us_venue(LsUsVenue::Nasdaq);
    assert!(matches!(
        rt.block_on(broker.ls_reconcile_order(&sc, &cxl_t, ledger, &c1, deadline()?))?,
        Observed::Known(ref s)
            if s.status == ReconcileStatus::Closed
                && s.vendor_id == "7801"
                && s.confirmed_cancelled.value() == "3"
    ));
    let link = rt
        .block_on(ledger.load_cancel_link(&cxl))?
        .ok_or("missing cancel link")?;
    assert_eq!(link.link_state, CancelLinkState::Consumed);
    assert_eq!(link.broker_cancel_id.as_deref(), Some("7802"));
    assert!(ledger.record_for(&cxl).and_then(|r| r.reconciled).is_none());
    assert!(ledger
        .record_for(&orig)
        .and_then(|r| r.reconciled)
        .is_some());
    Ok(())
}

#[test]
fn unknown_cancel_attributes_one_confirmed_child_kr_and_us() -> TestResult {
    let kr_unconfirmed = t0425_page(
        "",
        json!([(kr_row("8901", "0", "005930", (5, 2, 3, 72500, 0)))]),
    );
    let kr_confirmed = t0425_page(
        "",
        json!([
            (kr_row("8901", "0", "005930", (5, 2, 0, 72500, 0))),
            (kr_row("9101", "8901", "005930", (3, 0, 0, 0, 3)))
        ]),
    );
    let us_open = cosaq_page(json!([(us_row(
        "7801",
        "0",
        ("02", "82", "AAPL", ACCT_REF),
        (5, 2, 3, 0)
    ))]));
    let us_confirmed = cosaq_page(json!([
        (us_row("7801", "0", ("02", "82", "AAPL", ACCT_REF), (5, 2, 0, 0))),
        (us_row("7802", "7801", ("08", "82", "AAPL", ACCT_REF), (3, 0, 0, 3)))
    ]));
    let srv = MockLsOrderServer::start(vec![
        ack(AckTr::KrOrder, "0008901"),
        MockReply::DropTcp,
        us_page_done(kr_unconfirmed),
        us_page_done(kr_confirmed.clone()),
        us_page_done(kr_confirmed),
        ack(AckTr::UsOrderOrCancel, "0007801"),
        us_page_done(us_open),
        MockReply::DropTcp,
        us_page_done(us_confirmed),
    ])?;
    let ((broker, cli), rt, ledger) = (
        broker_and_client(&srv.origin)?,
        runtime()?,
        ledger_with_gen(1)?,
    );
    run_kr_unknown_cancel_recovery(&rt, &broker, &cli, &ledger)?;
    run_us_unknown_cancel_recovery(&rt, &broker, &cli, &ledger_with_gen(1)?)?;
    assert_eq!(srv.finish()?.len(), 9);
    Ok(())
}
