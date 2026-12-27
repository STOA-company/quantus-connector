//! tests: non-freezing cancel ACK, vendor_id==None mismatch block,
//! dedicated cancel terminal reconcile, anti-reuse of prior cancels, and TCP-drop recovery E2E.
use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Observed,
};
use quantus_connector::{
    kb_cancel_fingerprint, kb_order_fingerprint, Broker, BrokerConfig, ConnectorError, IntentKey,
    KbCancelDispatchOutcome, KbCancelOrderRequest, KbCancelReconcileTarget, KbCancelSubmitOutcome,
    KbNewOrderRequest, KbOrderClient, KbOrderDispatchOutcome, KbOrderError, KbOrderSubmitOutcome,
    KbReconcileTarget, KbUsVenue, KbWriteGuard, LedgerState, Market, Mode, OrderSide,
    PolicySnapshot, ReadOnly, ReconcileSnapshot, ReconcileStatus, Scope,
};
use tokio::runtime::Runtime;

use crate::fixtures::{kr_list, KrCancelAck, KrDayOrder, KrOrderAck};
use crate::server::pg_ledger::PgFaithfulTestLedger;
use crate::server::{
    approval, clock_at, deadline, intent_key, kb_ok, kr_write_cfg, policy, price, qty, runtime,
    scope, MockKbOrderServer, MockReply, TestResult, TEST_ACCOUNT,
};

struct WriteEnv<'a> {
    rt: &'a Runtime,
    client: &'a KbOrderClient,
    broker: &'a Broker<ReadOnly>,
    ledger: &'a PgFaithfulTestLedger,
    sc: &'a Scope,
    pol: &'a PolicySnapshot,
    approved_at: UtcInstant,
    dl: Deadline,
}

impl WriteEnv<'_> {
    fn submit_order(
        &self,
        key: &IntentKey,
        req: &KbNewOrderRequest,
        venue: Option<KbUsVenue>,
        clk: &FixedClock,
    ) -> Result<KbOrderSubmitOutcome, KbOrderError> {
        let fp = kb_order_fingerprint(self.sc, key, req, venue)?;
        let appr = approval(key, fp, 1, self.approved_at);
        let guard = KbWriteGuard {
            policy: self.pol,
            approval: &appr,
            intent_key: key,
            scope: self.sc,
        };
        self.rt.block_on(
            self.client
                .submit_order(&guard, req, self.ledger, clk, self.dl),
        )
    }

    fn cancel_order(
        &self,
        key: &IntentKey,
        req: &KbCancelOrderRequest,
        venue: Option<KbUsVenue>,
        clk: &FixedClock,
    ) -> Result<KbCancelSubmitOutcome, KbOrderError> {
        let fp = kb_cancel_fingerprint(self.sc, key, req, venue)?;
        let appr = approval(key, fp, 1, self.approved_at);
        let guard = KbWriteGuard {
            policy: self.pol,
            approval: &appr,
            intent_key: key,
            scope: self.sc,
        };
        self.rt.block_on(
            self.client
                .cancel_order(&guard, req, self.ledger, clk, self.dl),
        )
    }

    fn rec_order(
        &self,
        key: &IntentKey,
        order_id: &str,
        symbol: &str,
        clk: &FixedClock,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError> {
        let target = KbReconcileTarget {
            intent_key: key.clone(),
            order_id: order_id.to_owned(),
            symbol: symbol.to_owned(),
        };
        self.rt.block_on(self.broker.kb_reconcile_order(
            self.sc,
            &target,
            self.ledger,
            clk,
            self.dl,
        ))
    }

    fn rec_cancel(
        &self,
        cancel_key: &IntentKey,
        orig_key: &IntentKey,
        orig_id: &str,
        symbol: &str,
        clk: &FixedClock,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError> {
        let target = KbCancelReconcileTarget {
            cancel_intent_key: cancel_key.clone(),
            original_intent_key: orig_key.clone(),
            original_order_id: orig_id.to_owned(),
            symbol: symbol.to_owned(),
        };
        self.rt.block_on(self.broker.kb_reconcile_cancel(
            self.sc,
            &target,
            self.ledger,
            clk,
            self.dl,
        ))
    }
}

#[test]
fn e2e_submit_normal_cancel_ack_terminal_reconcile_then_next_order_succeeds() -> TestResult {
    let (rt, dl) = (runtime()?, deadline()?);
    let ((clk0, t0), (clk1, _), (clk2, _)) = (clock_at(0)?, clock_at(10)?, clock_at(20)?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;
    let confirmed = kr_list(vec![
        KrDayOrder::parent("0008901", "3", "0", "0"),
        KrDayOrder::confirmed_cancel("0008902", "0008901", "3"),
    ]);
    let srv = MockKbOrderServer::start(vec![
        kb_ok(KrOrderAck::new("0008901", "0000000003")),
        kb_ok(kr_list(vec![KrDayOrder::parent("0008901", "3", "0", "3")])),
        kb_ok(kr_list(vec![KrDayOrder::parent("0008901", "3", "0", "3")])),
        kb_ok(KrCancelAck::new("0008901", "0008902")),
        kb_ok(confirmed.clone()),
        kb_ok(confirmed),
        kb_ok(KrOrderAck::new("0008903", "0000000001")),
    ])?;
    let client = KbOrderClient::new(kr_write_cfg(&srv.origin))?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(kr_write_cfg(&srv.origin)))?;
    let (sc, pol) = (
        scope(Market::Kr, Mode::Demo),
        policy(Market::Kr, Mode::Demo, 1, t0)?,
    );
    let env = WriteEnv {
        rt: &rt,
        client: &client,
        broker: &broker,
        ledger: &ledger,
        sc: &sc,
        pol: &pol,
        approved_at: t0,
        dl,
    };
    let orig_key = intent_key("005930", OrderSide::Buy, 501);
    let orig_req =
        KbNewOrderRequest::limit("005930", OrderSide::Buy, qty("3")?, price("70000", "KRW")?);
    assert!(matches!(
        env.submit_order(&orig_key, &orig_req, None, &clk0)?,
        KbOrderSubmitOutcome::Dispatched { outcome: KbOrderDispatchOutcome::Accepted(ref r), .. } if r.order_id == "0008901"
    ));
    let cancel_key = intent_key("005930", OrderSide::Buy, 502);
    let cancel_req = KbCancelOrderRequest::new(orig_key.clone(), "005930", "0008901", qty("3")?);
    assert!(matches!(
        env.cancel_order(&cancel_key, &cancel_req, None, &clk0)?,
        KbCancelSubmitOutcome::Dispatched {
            outcome: KbCancelDispatchOutcome::CancelPendingReconcile { ref cancel_order_id, .. },
            record: Some(ref rec), ..
        } if cancel_order_id == "0008902" && rec.client_order_id.starts_with("kb-cxl-")
            && matches!(rec.state, LedgerState::Accepted { ref vendor_id, .. } if vendor_id == "cancel:0008902")
    ));
    assert_eq!(ledger.unresolved_unknown_count(TEST_ACCOUNT), 0);
    assert!(matches!(
        env.rec_order(&orig_key, "0008901", "005930", &clk1)?,
        Observed::Known(ref s) if s.status == ReconcileStatus::Closed
            && s.confirmed_cancelled == qty("3")? && s.cancels.contains_key("0008902")
    ));
    assert!(matches!(
        env.rec_cancel(&cancel_key, &orig_key, "0008901", "005930", &clk2)?,
        Observed::Known(ref s) if s.vendor_id == "0008901" && s.status == ReconcileStatus::Closed
            && s.cumulative_filled == qty("0")? && s.confirmed_cancelled == qty("3")? && s.open_remaining == qty("0")?
    ));
    cancel_link_tests::assert_consumed(&rt, &ledger, &cancel_key, "3")?;
    let next_key = intent_key("005930", OrderSide::Buy, 503);
    let next_req =
        KbNewOrderRequest::limit("005930", OrderSide::Buy, qty("1")?, price("70000", "KRW")?);
    assert!(matches!(
        env.submit_order(&next_key, &next_req, None, &clk2)?,
        KbOrderSubmitOutcome::Dispatched { outcome: KbOrderDispatchOutcome::Accepted(ref r), .. } if r.order_id == "0008903"
    ));
    assert_eq!(srv.finish()?.len(), 7);
    Ok(())
}

#[test]
fn unknown_without_vendor_id_blocks_attaching_unrelated_filled_order_zero_save() -> TestResult {
    let (rt, (clk0, t0), (clk1, _), dl) = (runtime()?, clock_at(0)?, clock_at(10)?, deadline()?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;
    let orig_key = intent_key("005930", OrderSide::Buy, 510);
    ledger.seed_accepted(&orig_key, "0008901", "3", "KRW", t0)?;
    let srv = MockKbOrderServer::start(vec![
        kb_ok(kr_list(vec![KrDayOrder::parent("0008901", "3", "0", "3")])),
        kb_ok(kr_list(vec![KrDayOrder::parent("0008901", "3", "0", "3")])),
        MockReply::DropTcp,
        MockReply::DropTcp,
    ])?;
    let client = KbOrderClient::new(kr_write_cfg(&srv.origin))?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(kr_write_cfg(&srv.origin)))?;
    let (sc, pol) = (
        scope(Market::Kr, Mode::Demo),
        policy(Market::Kr, Mode::Demo, 1, t0)?,
    );
    let env = WriteEnv {
        rt: &rt,
        client: &client,
        broker: &broker,
        ledger: &ledger,
        sc: &sc,
        pol: &pol,
        approved_at: t0,
        dl,
    };
    let cancel_key = intent_key("005930", OrderSide::Buy, 511);
    let cancel_req = KbCancelOrderRequest::new(orig_key, "005930", "0008901", qty("3")?);
    assert!(matches!(
        env.cancel_order(&cancel_key, &cancel_req, None, &clk0)?,
        KbCancelSubmitOutcome::Dispatched {
            outcome: KbCancelDispatchOutcome::Unknown { .. },
            record: Some(ref rec), ..
        } if rec.client_order_id.starts_with("kb-cxl-") && matches!(rec.state, LedgerState::Unknown { .. })
    ));
    assert_eq!(
        env.rec_order(&cancel_key, "0008999", "005930", &clk1)?,
        Observed::Unknown {
            reason: "kb_reconcile_cancel_intent_forbidden".to_owned()
        }
    );
    let nested_key = intent_key("005930", OrderSide::Buy, 512);
    let nested_req = KbCancelOrderRequest::new(cancel_key.clone(), "005930", "0008901", qty("3")?);
    assert_eq!(
        env.cancel_order(&nested_key, &nested_req, None, &clk0),
        Err(KbOrderError::PreSendRejected {
            reason: "kb_cancel_target_is_cancel_intent".to_owned()
        })
    );
    ledger.resolve_unknown(&cancel_key, "confirmed_not_sent")?;
    let unk_order_key = intent_key("005930", OrderSide::Buy, 513);
    let ord_req =
        KbNewOrderRequest::limit("005930", OrderSide::Buy, qty("3")?, price("70000", "KRW")?);
    assert!(matches!(
        env.submit_order(&unk_order_key, &ord_req, None, &clk0)?,
        KbOrderSubmitOutcome::Dispatched {
            outcome: KbOrderDispatchOutcome::Unknown { .. },
            ..
        }
    ));
    assert_eq!(
        env.rec_order(&unk_order_key, "0008999", "005930", &clk1)?,
        Observed::Unknown {
            reason: "kb_reconcile_missing_vendor_id".to_owned()
        }
    );
    assert_eq!(ledger.save_reconcile_calls(), 0);
    assert_eq!(srv.finish()?.len(), 4);
    Ok(())
}

#[path = "cancel_link_tests.rs"]
mod cancel_link_tests;
