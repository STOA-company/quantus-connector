//! Point-specific ledger fault injection, local freeze fallback, and PG16-parity invariants.
use std::future::Future;

use qb_types::{time::UtcInstant, Observed};
use quantus_connector::{
    kb_cancel_fingerprint, kb_order_fingerprint, AttemptOutcome, Broker, BrokerConfig,
    CancelClaimRequest, CancelLedgerPort, CancelLinkRecord, CancelLinkState, ClaimDecision,
    ClaimRequest, IntentKey, KbCancelDispatchOutcome, KbCancelOrderRequest, KbCancelSubmitOutcome,
    KbNewOrderRequest, KbOrderClient, KbOrderDispatchOutcome, KbOrderError, KbOrderSubmitOutcome,
    KbReconcileTarget, KbWriteGuard, LedgerError, LedgerRecord, LedgerState, MarkCancelSentRequest,
    Market, Mode, OrderLedgerPort, OrderSide, ReconcileSnapshot,
    KB_ACCOUNT_FROZEN_AFTER_OUTCOME_PERSIST_FAILURE,
};

use crate::fixtures::{kr_list, KrCancelAck, KrDayOrder, KrOrderAck};
use crate::server::pg_ledger::{PgFaithfulTestLedger, ERR_ACCOUNT_FROZEN_UNKNOWN};
use crate::server::{
    approval, clock_at, deadline, intent_key, kb_ok, kr_write_cfg, policy, price, qty, runtime,
    scope, MockKbOrderServer, TestResult, TEST_ACCOUNT,
};

struct PermanentRecordOutcomeOutageLedger<'a> {
    inner: &'a PgFaithfulTestLedger,
    reason: &'static str,
}

impl CancelLedgerPort for PermanentRecordOutcomeOutageLedger<'_> {
    async fn claim_cancel_sending(
        &self,
        request: &CancelClaimRequest,
    ) -> Result<ClaimDecision, LedgerError> {
        self.inner.claim_cancel_sending(request).await
    }

    async fn mark_cancel_sent(
        &self,
        _: &IntentKey,
        _: &MarkCancelSentRequest,
    ) -> Result<CancelLinkRecord, LedgerError> {
        Err(LedgerError::new(self.reason))
    }

    async fn consume_cancel(
        &self,
        key: &IntentKey,
        broker_cancel_id: Option<&str>,
    ) -> Result<CancelLinkRecord, LedgerError> {
        self.inner.consume_cancel(key, broker_cancel_id).await
    }

    async fn close_cancel_parent_closed(
        &self,
        key: &IntentKey,
    ) -> Result<CancelLinkRecord, LedgerError> {
        self.inner.close_cancel_parent_closed(key).await
    }

    async fn expire_stale_sending_for_account(
        &self,
        account_id: &str,
        now: UtcInstant,
    ) -> Result<Vec<IntentKey>, LedgerError> {
        self.inner
            .expire_stale_sending_for_account(account_id, now)
            .await
    }

    async fn load_cancel_link(
        &self,
        key: &IntentKey,
    ) -> Result<Option<CancelLinkRecord>, LedgerError> {
        self.inner.load_cancel_link(key).await
    }
}

impl OrderLedgerPort for PermanentRecordOutcomeOutageLedger<'_> {
    fn claim_sending<'a>(
        &'a self,
        request: &'a ClaimRequest,
    ) -> impl Future<Output = Result<ClaimDecision, LedgerError>> + Send + 'a {
        self.inner.claim_sending(request)
    }

    fn record_outcome<'a>(
        &'a self,
        _intent_key: &'a IntentKey,
        _attempt_id: u64,
        _outcome: &'a AttemptOutcome,
    ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
        let err = LedgerError::new(self.reason);
        async move { Err(err) }
    }

    fn load_record<'a>(
        &'a self,
        intent_key: &'a IntentKey,
    ) -> impl Future<Output = Result<Option<LedgerRecord>, LedgerError>> + Send + 'a {
        self.inner.load_record(intent_key)
    }

    fn save_reconcile<'a>(
        &'a self,
        intent_key: &'a IntentKey,
        snapshot: &'a ReconcileSnapshot,
    ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
        self.inner.save_reconcile(intent_key, snapshot)
    }
}

struct FaultCtx<'a> {
    rt: &'a tokio::runtime::Runtime,
    client: &'a KbOrderClient,
    ledger: &'a PgFaithfulTestLedger,
    sc: &'a quantus_connector::Scope,
    pol: &'a quantus_connector::PolicySnapshot,
    t0: qb_types::time::UtcInstant,
    clk: &'a qb_types::time::FixedClock,
    dl: qb_types::time::Deadline,
}

impl FaultCtx<'_> {
    fn submit_buy(&self, seq: u32) -> Result<KbOrderSubmitOutcome, KbOrderError> {
        let key = intent_key("005930", OrderSide::Buy, seq);
        let Ok(q) = qty("1") else {
            return Err(KbOrderError::InvalidConfig {
                reason: "bad_qty".to_owned(),
            });
        };
        let Ok(p) = price("70000", "KRW") else {
            return Err(KbOrderError::InvalidConfig {
                reason: "bad_price".to_owned(),
            });
        };
        let req = KbNewOrderRequest::limit("005930", OrderSide::Buy, q, p);
        let appr = approval(
            &key,
            kb_order_fingerprint(self.sc, &key, &req, None)?,
            1,
            self.t0,
        );
        let guard = KbWriteGuard {
            policy: self.pol,
            approval: &appr,
            intent_key: &key,
            scope: self.sc,
        };
        self.rt.block_on(
            self.client
                .submit_order(&guard, &req, self.ledger, self.clk, self.dl),
        )
    }
}

#[test]
fn point_fault_injection_claim_outcome_fallback_and_save_reconcile_failures() -> TestResult {
    let (rt, (clk0, t0), (clk1, _), dl) = (runtime()?, clock_at(0)?, clock_at(10)?, deadline()?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;
    let srv = MockKbOrderServer::start(vec![
        kb_ok(KrOrderAck::new("0008909", "0000000001")),
        kb_ok(kr_list(vec![KrDayOrder::parent("0008915", "1", "1", "0")])),
    ])?;
    let client = KbOrderClient::new(kr_write_cfg(&srv.origin))?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(kr_write_cfg(&srv.origin)))?;
    let (sc, pol) = (
        scope(Market::Kr, Mode::Demo),
        policy(Market::Kr, Mode::Demo, 1, t0)?,
    );
    let ctx = FaultCtx {
        rt: &rt,
        client: &client,
        ledger: &ledger,
        sc: &sc,
        pol: &pol,
        t0,
        clk: &clk0,
        dl,
    };

    // Point 1: claim_sending fails -> 0 HTTP POSTs.
    ledger.inject_fail_next_claim("pg_claim_down");
    assert_eq!(
        ctx.submit_buy(201),
        Err(KbOrderError::LedgerUnavailable {
            reason: "pg_claim_down".to_owned()
        })
    );

    // Point 2: transient 1-shot record_outcome failure triggers Unknown fallback -> PG freezes account!
    ledger.inject_fail_next_record_outcome("pg_outcome_down");
    let out2 = ctx.submit_buy(202)?;
    assert!(matches!(
        out2,
        KbOrderSubmitOutcome::Dispatched {
            attempt_id: 1,
            outcome: KbOrderDispatchOutcome::Unknown { ref reason },
            record: Some(ref rec),
            ..
        } if reason == "kb_ledger_record_outcome_failed:pg_outcome_down"
            && matches!(rec.state, LedgerState::Unknown { ref reason, .. } if reason == "kb_record_outcome_persist_failed")
    ));
    assert_eq!(ledger.unresolved_unknown_count(TEST_ACCOUNT), 1);
    assert_eq!(
        ctx.submit_buy(204),
        Err(KbOrderError::LedgerUnavailable {
            reason: ERR_ACCOUNT_FROZEN_UNKNOWN.to_owned()
        })
    );

    // Point 3: save_reconcile fails AFTER SSQM2341 read -> fail-closed Observed::Unknown.
    let k3 = intent_key("005930", OrderSide::Buy, 203);
    ledger.seed_accepted(&k3, "0008915", "1", "KRW", t0)?;
    ledger.inject_fail_next_save_reconcile("pg_save_down");
    let target = KbReconcileTarget {
        intent_key: k3,
        order_id: "0008915".to_owned(),
        symbol: "005930".to_owned(),
    };
    assert_eq!(
        rt.block_on(broker.kb_reconcile_order(&sc, &target, &ledger, &clk1, dl))?,
        Observed::Unknown {
            reason: "kb_reconcile_ledger_save_failed:pg_save_down".to_owned()
        }
    );
    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs.first().and_then(|r| r.tr()), Some("ssam1802"));
    assert_eq!(reqs.get(1).and_then(|r| r.tr()), Some("ssqm2341"));
    Ok(())
}

#[test]
fn cancel_post_record_outcome_failure_freezes_account_locally_zero_claim_zero_http() -> TestResult {
    let (rt, (clk0, t0), dl) = (runtime()?, clock_at(0)?, deadline()?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;
    let orig_key = intent_key("005930", OrderSide::Buy, 401);
    ledger.seed_accepted(&orig_key, "0008901", "3", "KRW", t0)?;
    let ssqm_open = kr_list(vec![KrDayOrder::parent("0008901", "3", "0", "3")]);
    let srv = MockKbOrderServer::start(vec![
        kb_ok(ssqm_open.clone()),
        kb_ok(ssqm_open),
        kb_ok(KrCancelAck::new("0008901", "0008902")),
    ])?;
    let client = KbOrderClient::new(kr_write_cfg(&srv.origin))?;
    let (sc, pol) = (
        scope(Market::Kr, Mode::Demo),
        policy(Market::Kr, Mode::Demo, 1, t0)?,
    );
    let cancel_key = intent_key("005930", OrderSide::Buy, 402);
    let cancel_req = KbCancelOrderRequest::new(orig_key, "005930", "0008901", qty("3")?);
    let cancel_appr = approval(
        &cancel_key,
        kb_cancel_fingerprint(&sc, &cancel_key, &cancel_req, None)?,
        1,
        t0,
    );
    let cancel_guard = KbWriteGuard {
        policy: &pol,
        approval: &cancel_appr,
        intent_key: &cancel_key,
        scope: &sc,
    };
    let outage = PermanentRecordOutcomeOutageLedger {
        inner: &ledger,
        reason: "pg_outcome_permanent_outage",
    };
    let cancel_out =
        rt.block_on(client.cancel_order(&cancel_guard, &cancel_req, &outage, &clk0, dl))?;
    assert!(matches!(
        cancel_out,
        KbCancelSubmitOutcome::Dispatched {
            outcome: KbCancelDispatchOutcome::Unknown { ref reason },
            record: None,
            ..
        } if reason == "kb_ledger_record_outcome_failed:pg_outcome_permanent_outage"
    ));
    assert_eq!(
        ledger.record_for(&cancel_key).map(|r| r.state),
        Some(LedgerState::Sending)
    );
    assert_eq!(ledger.unresolved_unknown_count(TEST_ACCOUNT), 0);
    let claims_before = ledger.claim_calls();
    assert_eq!(claims_before, 0);
    let link = rt
        .block_on(ledger.load_cancel_link(&cancel_key))?
        .ok_or("cancel claim must have created a link")?;
    assert_eq!(link.link_state, CancelLinkState::Sending);
    assert!(link.lease_until.is_some());

    // Follow-up new order with a DIFFERENT intent key on the same account: 0 claims, 0 HTTP!
    let ctx = FaultCtx {
        rt: &rt,
        client: &client,
        ledger: &ledger,
        sc: &sc,
        pol: &pol,
        t0,
        clk: &clk0,
        dl,
    };
    assert_eq!(
        ctx.submit_buy(403),
        Err(KbOrderError::LedgerUnavailable {
            reason: KB_ACCOUNT_FROZEN_AFTER_OUTCOME_PERSIST_FAILURE.to_owned()
        })
    );
    assert_eq!(ledger.claim_calls(), claims_before);
    let reqs = srv.finish()?;
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs.get(2).and_then(|r| r.tr()), Some("ssam1806"));
    Ok(())
}
