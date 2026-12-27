use crate::replies::{ack, kr_row, AckTr};

use qb_types::{Observed, Qty};
use quantus_connector::{
    Broker, CancelLedgerPort, CancelLinkState, IntentKey, LsCancelDispatchOutcome,
    LsCancelOrderRequest, LsCancelSubmitOutcome, LsNewOrderRequest, LsOrderClient, LsOrderError,
    LsOrderSubmitOutcome, LsReconcileTarget, LsWriteGuard, Market, OrderSide, PolicySnapshot,
    ReadOnly, ReconcileStatus, Scope,
};
use serde_json::json;

use crate::harness::{
    broker_and_client, cancel_approval, clock_at, deadline, intent, kr_limit_req, ledger_with_gen,
    order_approval, policy, runtime, scope, t0425_page, us_page_done, MockLsOrderServer, MockReply,
    PgFaithfulTestLedger, TestResult, ACCT_REF, ERR_ACCOUNT_FROZEN_UNKNOWN,
    ERR_INVALID_STATE_TRANSITION, FIXED_UNIX_SECS,
};

struct PartialCancelCtx<'a> {
    rt: &'a tokio::runtime::Runtime,
    cli: &'a LsOrderClient,
    ledger: &'a PgFaithfulTestLedger,
    sc: &'a Scope,
    pol: &'a PolicySnapshot,
}

impl PartialCancelCtx<'_> {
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
            self.try_order(next_key, next_req, FIXED_UNIX_SECS + 12)?,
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

fn second_cancel_replies() -> Vec<MockReply> {
    let kr_after_first = t0425_page(
        "",
        json!([
            (kr_row("8901", "0", "005930", (10, 0, 7, 72500, 0))),
            (kr_row("9101", "8901", "005930", (3, 0, 0, 0, 3)))
        ]),
    );
    let kr_spoofed_same_id = t0425_page(
        "",
        json!([
            (kr_row("8901", "0", "005930", (10, 0, 4, 72500, 0))),
            (kr_row("9101", "8901", "005930", (6, 0, 0, 0, 6)))
        ]),
    );
    let kr_after_second = t0425_page(
        "",
        json!([
            (kr_row("8901", "0", "005930", (10, 0, 4, 72500, 0))),
            (kr_row("9101", "8901", "005930", (3, 0, 0, 0, 3))),
            (kr_row("9102", "8901", "005930", (3, 0, 0, 0, 3)))
        ]),
    );
    vec![
        ack(AckTr::KrOrder, "0008901"),
        ack(AckTr::KrCancel, "0009101"),
        us_page_done(kr_after_first.clone()),
        us_page_done(kr_after_first.clone()),
        MockReply::DropTcp,
        us_page_done(kr_after_first),
        us_page_done(kr_spoofed_same_id),
        us_page_done(kr_after_second),
    ]
}

fn kr_partial_cancel_req(
    orig_key: IntentKey,
) -> Result<LsCancelOrderRequest, Box<dyn std::error::Error>> {
    Ok(LsCancelOrderRequest {
        order_id: "0008901".to_owned(),
        symbol: "005930".to_owned(),
        quantity: Qty::parse("3")?,
        us_venue: None,
        ord_dt: None,
        original_intent_key: orig_key,
    })
}

fn setup_kr_first_partial_cancel(
    ctx: &PartialCancelCtx<'_>,
    broker: &Broker<ReadOnly>,
    orig: &IntentKey,
    cxl1: &IntentKey,
) -> TestResult {
    drop(ctx.try_order(
        orig,
        &kr_limit_req("005930", "10", "72500")?,
        FIXED_UNIX_SECS,
    )??);
    drop(ctx.cancel(cxl1, &kr_partial_cancel_req(orig.clone())?, FIXED_UNIX_SECS)?);
    let c1 = clock_at(FIXED_UNIX_SECS + 5)?;
    let orig_t = LsReconcileTarget::new(orig.clone(), "8901", "005930");
    let cxl1_t = LsReconcileTarget::new(cxl1.clone(), "8901", "005930");
    assert!(matches!(
        ctx.rt.block_on(broker.ls_reconcile_order(ctx.sc, &orig_t, ctx.ledger, &c1, deadline()?))?,
        Observed::Known(ref s)
            if s.status == ReconcileStatus::Open
                && s.confirmed_cancelled.value() == "3"
                && s.open_remaining.value() == "7"
                && s.cancels.contains_key("9101")
    ));
    assert!(matches!(
        ctx.rt.block_on(broker.ls_reconcile_order(ctx.sc, &cxl1_t, ctx.ledger, &c1, deadline()?))?,
        Observed::Known(ref s) if s.status == ReconcileStatus::Open && s.vendor_id == "8901" && s.cancels.contains_key("9101")
    ));
    Ok(())
}

#[test]
fn unknown_second_cancel_never_reuses_prior_partial_cancel_evidence() -> TestResult {
    let srv = MockLsOrderServer::start(second_cancel_replies())?;
    let ((broker, cli), rt, ledger) = (
        broker_and_client(&srv.origin)?,
        runtime()?,
        ledger_with_gen(1)?,
    );
    let (sc, pol) = (
        scope(Market::Kr),
        policy(&scope(Market::Kr), "1000000", "KRW", 1)?,
    );
    let ctx = PartialCancelCtx {
        rt: &rt,
        cli: &cli,
        ledger: &ledger,
        sc: &sc,
        pol: &pol,
    };
    let (orig, cxl1, cxl2, next) = (
        intent("005930", OrderSide::Buy, 401),
        intent("005930", OrderSide::Buy, 402),
        intent("005930", OrderSide::Buy, 403),
        intent("005930", OrderSide::Buy, 404),
    );
    setup_kr_first_partial_cancel(&ctx, &broker, &orig, &cxl1)?;

    assert!(matches!(
        ctx.cancel(&cxl2, &kr_partial_cancel_req(orig)?, FIXED_UNIX_SECS + 6)?,
        LsCancelSubmitOutcome::Dispatched {
            outcome: LsCancelDispatchOutcome::Unknown { .. },
            record: Some(ref rec),
            ..
        } if rec.client_order_id.contains("-p3-i9101-")
    ));
    let next_req = kr_limit_req("005930", "1", "72500")?;
    let (c2, c3) = (
        clock_at(FIXED_UNIX_SECS + 10)?,
        clock_at(FIXED_UNIX_SECS + 15)?,
    );
    let cxl2_t = LsReconcileTarget::new(cxl2.clone(), "8901", "005930");

    for expected in [
        "ls_unknown_cancel_evidence_ambiguous",
        "ls_reconcile_conflicting_cancel_qty",
    ] {
        assert!(matches!(
            rt.block_on(broker.ls_reconcile_order(&sc, &cxl2_t, &ledger, &c2, deadline()?))?,
            Observed::Unknown { ref reason } if reason == expected
        ));
        assert!(ledger
            .record_for(&cxl2)
            .and_then(|r| r.reconciled)
            .is_none());
        ctx.assert_frozen_and_unresolvable(&cxl2, &next, &next_req)?;
    }

    assert!(matches!(
        rt.block_on(broker.ls_reconcile_order(&sc, &cxl2_t, &ledger, &c3, deadline()?))?,
        Observed::Known(ref s)
            if s.status == ReconcileStatus::Open
                && s.vendor_id == "8901"
                && s.confirmed_cancelled.value() == "6"
                && s.cancels.len() == 2
                && s.cancels.contains_key("9102")
    ));
    let link = rt
        .block_on(ledger.load_cancel_link(&cxl2))?
        .ok_or("missing cancel link")?;
    assert_eq!(link.broker_cancel_id.as_deref(), Some("9102"));
    assert_eq!(link.link_state, CancelLinkState::Consumed);
    assert_eq!(srv.finish()?.len(), 8);
    Ok(())
}
