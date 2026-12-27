use crate::wire_fixtures::{kr_inquiry, kr_parent_row, KrInquiryRow};
use qb_types::{Currency, Observed, Price, Qty};
use quantus_connector::{
    Broker, BrokerConfig, ConnectorError, IntentKey, LedgerState, Market, Mode,
    NhCancelReconcileTarget, NhKrVenue, NhOrderClient, NhOrderDispatchOutcome,
    NhOrderSubmitOutcome, NhReconcileTarget, OrderSide, ReadOnly, ReconcileSnapshot,
    ReconcileStatus,
};

use crate::{
    pg_faithful_ledger::PgFaithfulTestLedger,
    server::{
        deadline, expect_known, fixed_clock, guard, intent, kr_limit_req, ledger_with_gen,
        nh_scope, order_approval, policy, runtime, unlocked_nh_config, MockReply,
        OrderLoopbackServer, TestResult,
    },
};

const AMBIGUOUS: &str = "nh_kr_order_linkage_ambiguous";

fn kr_row(itg_no: &'static str, mkt_no: Option<&'static str>) -> KrInquiryRow {
    kr_parent_row(itg_no, mkt_no, "72000", ["10", "0", "0", "10"])
}

/// A child (correction/cancel) row is never an original order, so it is outside the day scope.
fn child_row(itg_no: &'static str, parent: &'static str) -> KrInquiryRow {
    let mut row = kr_row(itg_no, None);
    row.order.org_itg_orr_no = Some(parent);
    row
}

/// One KR order whose submit response was lost (ledger `Unknown`), plus NH inquiry replies.
struct UnknownFixture {
    rt: tokio::runtime::Runtime,
    clock: qb_types::time::FixedClock,
    srv: OrderLoopbackServer,
    broker: Broker<ReadOnly>,
    ledger: PgFaithfulTestLedger,
    key: IntentKey,
}

impl UnknownFixture {
    fn new(inquiries: Vec<MockReply>) -> Result<Self, Box<dyn std::error::Error>> {
        let (clock, now) = fixed_clock()?;
        let rt = runtime()?;
        let mut replies = vec![MockReply::DropTcp];
        replies.extend(inquiries);
        let srv = OrderLoopbackServer::start(replies)?;
        let client = NhOrderClient::new(unlocked_nh_config(&srv.origin, false)?)?;
        let broker = Broker::read_only(
            BrokerConfig::new().with_nh(unlocked_nh_config(&srv.origin, false)?),
        )?;
        let ledger = ledger_with_gen(1)?;
        let (sc, pol) = (
            nh_scope(Market::Kr, Mode::Demo),
            policy(Market::Kr, Mode::Demo, 1, "10000000")?,
        );
        let key = intent("005930", OrderSide::Buy, 1);
        let req = kr_limit_req(OrderSide::Buy, "10", "72000", Some(NhKrVenue::Krx))?;
        let app = order_approval(&sc, &key, &req, 1, now)?;
        let out = rt.block_on(client.submit_order(
            &guard(&pol, &app, &key, &sc),
            &req,
            &ledger,
            &clock,
            deadline()?,
        ))?;
        assert!(matches!(
            out,
            NhOrderSubmitOutcome::Dispatched {
                outcome: NhOrderDispatchOutcome::Unknown { .. },
                ..
            }
        ));
        Ok(Self {
            rt,
            clock,
            srv,
            broker,
            ledger,
            key,
        })
    }

    fn target(
        &self,
        itg_hint: Option<&str>,
    ) -> Result<NhReconcileTarget, Box<dyn std::error::Error>> {
        Ok(NhReconcileTarget::kr_unknown(
            self.key.clone(),
            itg_hint.map(str::to_owned),
            "005930",
            OrderSide::Buy,
            Qty::parse("10")?,
            Price::parse("72000", Currency::new("KRW")?)?,
        )
        .with_trade_date("20261127"))
    }

    fn reconcile(
        &self,
        target: &NhReconcileTarget,
    ) -> Result<Observed<ReconcileSnapshot>, Box<dyn std::error::Error>> {
        Ok(self.rt.block_on(self.broker.nh_reconcile_order(
            &nh_scope(Market::Kr, Mode::Demo),
            target,
            &self.ledger,
            &self.clock,
            deadline()?,
        ))?)
    }

    fn finish(self) -> Result<usize, Box<dyn std::error::Error>> {
        Ok(self.srv.finish()?.len())
    }
}

#[test]
fn unknown_scope_zero_or_many_rows_stay_unknown_zero_save() -> TestResult {
    let fx = UnknownFixture::new(vec![
        kr_inquiry(&[child_row("0090009", "0090001")])?,
        kr_inquiry(&[kr_row("0090001", None), kr_row("0090002", Some("0001002"))])?,
        kr_inquiry(&[kr_row("0090001", None), kr_row("0090002", Some("0001002"))])?,
    ])?;
    assert!(matches!(
        fx.reconcile(&fx.target(None)?)?,
        Observed::Unknown { ref reason } if reason == "nh_reconcile_order_not_found"
    ));
    assert!(matches!(
        fx.reconcile(&fx.target(None)?)?,
        Observed::Unknown { ref reason } if reason == AMBIGUOUS
    ));
    assert!(matches!(
        fx.reconcile(&fx.target(Some("itg:0090001"))?)?,
        Observed::Unknown { ref reason } if reason == AMBIGUOUS
    ));
    assert_eq!(fx.ledger.save_reconcile_calls(), 0);
    let rec = fx.ledger.record_for(&fx.key).ok_or("missing record")?;
    assert!(rec.reconciled.is_none() && matches!(rec.state, LedgerState::Unknown { .. }));
    assert_eq!(fx.finish()?, 4);
    Ok(())
}

#[test]
fn unknown_scope_single_row_without_mkt_uses_itg_vendor_id_twice() -> TestResult {
    let fx = UnknownFixture::new(vec![
        kr_inquiry(&[kr_row("0090001", None)])?,
        kr_inquiry(&[kr_row("0090001", None)])?,
    ])?;
    let hinted = fx.target(Some("itg:0090001"))?;
    let first = expect_known(fx.reconcile(&hinted)?, "first itg reconcile")?;
    assert_eq!(
        (first.vendor_id.as_str(), first.status),
        ("itg:0090001", ReconcileStatus::Open)
    );
    let second = expect_known(fx.reconcile(&fx.target(None)?)?, "second itg reconcile")?;
    assert_eq!(second.vendor_id, "itg:0090001");
    assert_eq!(fx.ledger.save_reconcile_calls(), 2);
    assert_eq!(fx.finish()?, 3);
    Ok(())
}

#[test]
fn unknown_scope_single_row_with_mkt_uses_mkt_vendor_id() -> TestResult {
    let fx = UnknownFixture::new(vec![kr_inquiry(&[kr_row("0090001", Some("0001001"))])?])?;
    let snap = expect_known(fx.reconcile(&fx.target(None)?)?, "mkt reconcile")?;
    assert_eq!(
        (
            snap.vendor_id.as_str(),
            snap.open_remaining.value().as_str()
        ),
        ("mkt:0001001", "10")
    );
    assert_eq!(fx.finish()?, 2);
    Ok(())
}

#[test]
fn unknown_scope_itg_hint_mismatch_stays_unknown() -> TestResult {
    let fx = UnknownFixture::new(vec![kr_inquiry(&[kr_row("0090001", None)])?])?;
    assert!(matches!(
        fx.reconcile(&fx.target(Some("itg:0090002"))?)?,
        Observed::Unknown { ref reason } if reason == AMBIGUOUS
    ));
    assert_eq!(fx.ledger.save_reconcile_calls(), 0);
    assert_eq!(fx.finish()?, 2);
    Ok(())
}

#[test]
fn accepted_ledger_without_mkt_id_fails_closed_before_nh_call() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(vec![])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_nh(unlocked_nh_config(&srv.origin, false)?))?;
    let ledger = ledger_with_gen(1)?;
    let key = intent("005930", OrderSide::Buy, 7);
    ledger.seed_accepted(&key, "mkt:0001001", "10", "KRW", now)?;
    for hint in [None, Some("itg:0090001".to_owned())] {
        let target = NhReconcileTarget::kr_unknown(
            key.clone(),
            hint,
            "005930",
            OrderSide::Buy,
            Qty::parse("10")?,
            Price::parse("72000", Currency::new("KRW")?)?,
        )
        .with_trade_date("20261127");
        assert!(matches!(
            rt.block_on(broker.nh_reconcile_order(
                &nh_scope(Market::Kr, Mode::Demo),
                &target,
                &ledger,
                &clock,
                deadline()?
            ))?,
            Observed::Unknown { ref reason } if reason == "nh_reconcile_kr_order_id_required"
        ));
    }
    assert_eq!((ledger.save_reconcile_calls(), srv.finish()?.len()), (0, 0));
    Ok(())
}

#[test]
fn cancel_reconcile_rejects_unknown_scope_original() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(vec![])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_nh(unlocked_nh_config(&srv.origin, false)?))?;
    let ledger = ledger_with_gen(1)?;
    let original = NhReconcileTarget::kr_unknown(
        intent("005930", OrderSide::Buy, 8),
        None,
        "005930",
        OrderSide::Buy,
        Qty::parse("10")?,
        Price::parse("72000", Currency::new("KRW")?)?,
    );
    let target = NhCancelReconcileTarget::new(intent("005930", OrderSide::Buy, 9), original);
    assert!(matches!(
        rt.block_on(broker.nh_reconcile_unknown_cancel(
            &nh_scope(Market::Kr, Mode::Demo),
            &target,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(ConnectorError::InvalidConfig { ref reason }) if reason == "nh_invalid_reconcile_order_id"
    ));
    assert_eq!(srv.finish()?.len(), 0);
    Ok(())
}
