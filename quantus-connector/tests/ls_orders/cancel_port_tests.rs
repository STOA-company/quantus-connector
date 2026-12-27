use qb_types::{Currency, Observed, Qty};
use quantus_connector::{
    ls_cancel_fingerprint, Broker, CancelAttributionMode, CancelClaimRequest, CancelLedgerPort,
    CancelLinkRecord, CancelLinkState, ClaimDecision, ClaimRequest, IntentKey, LedgerState,
    LsCancelDispatchOutcome, LsCancelOrderRequest, LsCancelSubmitOutcome, LsNewOrderRequest,
    LsOrderClient, LsOrderDispatchOutcome, LsOrderError, LsOrderSubmitOutcome, LsReconcileTarget,
    LsUsVenue, LsWriteGuard, Market, OrderSide, PolicySnapshot, ReadOnly, ReconcileSnapshot,
    ReconcileStatus, Scope,
};
use serde_json::json;

use crate::{
    harness::{
        broker_and_client, cancel_approval, clock_at, deadline, instant, intent, kr_limit_req,
        ledger_with_gen, order_approval, policy, runtime, scope, us_limit_req, us_page_done,
        write_cfg, MockLsOrderServer, PgFaithfulTestLedger, TestResult, ACCT_REF, FIXED_UNIX_SECS,
        ORD_DT,
    },
    replies::{ack, kr_page, kr_row, us_page, us_row, AckTr},
};

struct Scenario {
    runtime: tokio::runtime::Runtime,
    client: LsOrderClient,
    broker: Broker<ReadOnly>,
    ledger: PgFaithfulTestLedger,
    scope: Scope,
    policy: PolicySnapshot,
}

impl Scenario {
    fn new(origin: &str, market: Market) -> Result<Self, Box<dyn std::error::Error>> {
        let (broker, client) = broker_and_client(origin)?;
        let scope = scope(market);
        let currency = if market == Market::Kr { "KRW" } else { "USD" };
        Ok(Self {
            runtime: runtime()?,
            client,
            broker,
            ledger: ledger_with_gen(1)?,
            policy: policy(&scope, "1000000", currency, 1)?,
            scope,
        })
    }

    fn submit(
        &self,
        key: &IntentKey,
        request: &LsNewOrderRequest,
        offset: i64,
    ) -> Result<Result<LsOrderSubmitOutcome, LsOrderError>, Box<dyn std::error::Error>> {
        let approval = order_approval(&self.scope, key, request, None, 1)?;
        let guard = LsWriteGuard {
            scope: &self.scope,
            policy: &self.policy,
            intent_key: key,
            approval: &approval,
            market_reference_price: None,
        };
        let clock = clock_at(FIXED_UNIX_SECS + offset)?;
        Ok(self.runtime.block_on(self.client.submit_order(
            &guard,
            request,
            &self.ledger,
            &clock,
            deadline()?,
        )))
    }

    fn cancel(
        &self,
        key: &IntentKey,
        request: &LsCancelOrderRequest,
        offset: i64,
    ) -> Result<Result<LsCancelSubmitOutcome, LsOrderError>, Box<dyn std::error::Error>> {
        let approval = cancel_approval(&self.scope, key, request, 1)?;
        let guard = LsWriteGuard {
            scope: &self.scope,
            policy: &self.policy,
            intent_key: key,
            approval: &approval,
            market_reference_price: None,
        };
        let clock = clock_at(FIXED_UNIX_SECS + offset)?;
        Ok(self.runtime.block_on(self.client.cancel_order(
            &guard,
            request,
            &self.ledger,
            &clock,
            deadline()?,
        )))
    }

    fn link(&self, key: &IntentKey) -> Result<CancelLinkRecord, Box<dyn std::error::Error>> {
        self.runtime
            .block_on(self.ledger.load_cancel_link(key))?
            .ok_or_else(|| "missing cancel link".into())
    }

    fn reconcile(
        &self,
        key: &IntentKey,
        offset: i64,
    ) -> Result<Observed<ReconcileSnapshot>, Box<dyn std::error::Error>> {
        let target = LsReconcileTarget::new(key.clone(), "8901", "005930");
        let clock = clock_at(FIXED_UNIX_SECS + offset)?;
        Ok(self.runtime.block_on(self.broker.ls_reconcile_order(
            &self.scope,
            &target,
            &self.ledger,
            &clock,
            deadline()?,
        ))?)
    }
}

fn kr_cancel(parent: &IntentKey) -> Result<LsCancelOrderRequest, Box<dyn std::error::Error>> {
    Ok(LsCancelOrderRequest {
        original_intent_key: parent.clone(),
        order_id: "0008901".to_owned(),
        symbol: "005930".to_owned(),
        quantity: Qty::parse("3")?,
        us_venue: None,
        ord_dt: None,
    })
}

fn duplicate_cancel_ack_server() -> Result<MockLsOrderServer, Box<dyn std::error::Error>> {
    let page = us_page_done(kr_page(
        "",
        json!([
            (kr_row("8901", "0", "005930", (10, 0, 7, 72500, 0))),
            (kr_row("9101", "8901", "005930", (3, 0, 0, 0, 3)))
        ]),
    ));
    Ok(MockLsOrderServer::start(vec![
        ack(AckTr::KrOrder, "0008901"),
        ack(AckTr::KrCancel, "0009101"),
        ack(AckTr::KrCancel, "0009101"),
        page.clone(),
        page.clone(),
        page.clone(),
        page,
    ])?)
}

#[test]
fn same_broker_child_is_idempotent_for_one_link_and_conflicts_on_a_second() -> TestResult {
    let server = duplicate_cancel_ack_server()?;
    let run = Scenario::new(&server.origin, Market::Kr)?;
    let (parent, first, second) = (
        intent("005930", OrderSide::Buy, 501),
        intent("005930", OrderSide::Buy, 502),
        intent("005930", OrderSide::Buy, 503),
    );
    drop(run.submit(&parent, &kr_limit_req("005930", "10", "72500")?, 0)??);
    let request = kr_cancel(&parent)?;
    assert!(matches!(
        run.cancel(&first, &request, 1)??,
        LsCancelSubmitOutcome::Dispatched {
            outcome: LsCancelDispatchOutcome::CancelPendingReconcile { .. },
            ..
        }
    ));
    let sending_completed = run.link(&first)?;
    assert_eq!(
        sending_completed.attribution_mode,
        CancelAttributionMode::PerCancel
    );
    assert_eq!(sending_completed.link_state, CancelLinkState::Sent);
    assert_eq!(sending_completed.lease_until, None);
    assert!(matches!(
        run.cancel(&second, &request, 1)??,
        LsCancelSubmitOutcome::Dispatched {
            outcome: LsCancelDispatchOutcome::CancelPendingReconcile { .. },
            ..
        }
    ));

    run.ledger
        .inject_fail_next_save_reconcile("parent_save_unavailable");
    assert!(
        matches!(run.reconcile(&first, 2)?, Observed::Unknown { reason }
        if reason.contains("parent_save_unavailable"))
    );
    assert_eq!(run.link(&first)?, sending_completed);

    assert!(
        matches!(run.reconcile(&first, 3)?, Observed::Known(ref parent)
        if parent.open_remaining.value() == "7" && parent.cancels.contains_key("9101"))
    );
    let consumed = run.link(&first)?;
    assert_eq!(consumed.link_state, CancelLinkState::Consumed);
    assert_eq!(consumed.broker_cancel_id.as_deref(), Some("9101"));
    assert_eq!(consumed.consumed_qty.value(), "3");
    assert!(matches!(run.reconcile(&first, 4)?, Observed::Known(_)));
    assert_eq!(run.link(&first)?, consumed);

    assert!(
        matches!(run.reconcile(&second, 6)?, Observed::Unknown { reason }
        if reason.starts_with("ls_reconcile_consume_cancel_failed:"))
    );
    assert_eq!(run.link(&first)?, consumed);
    assert_eq!(run.link(&second)?.broker_cancel_id, None);
    for cancel in [first, second] {
        assert!(run
            .ledger
            .record_for(&cancel)
            .ok_or("missing cancel record")?
            .reconciled
            .is_none());
    }
    assert!(run
        .ledger
        .record_for(&parent)
        .ok_or("missing parent record")?
        .reconciled
        .is_some());
    assert_eq!(server.finish()?.len(), 7);
    Ok(())
}

#[test]
fn full_parent_fill_supersedes_acknowledged_cancel() -> TestResult {
    let page = us_page_done(kr_page(
        "",
        json!([(kr_row("8901", "0", "005930", (5, 5, 0, 72500, 0)))]),
    ));
    let server = MockLsOrderServer::start(vec![
        ack(AckTr::KrOrder, "0008901"),
        ack(AckTr::KrCancel, "0009101"),
        page.clone(),
        page,
    ])?;
    let run = Scenario::new(&server.origin, Market::Kr)?;
    let parent = intent("005930", OrderSide::Buy, 504);
    let cancel = intent("005930", OrderSide::Buy, 505);
    drop(run.submit(&parent, &kr_limit_req("005930", "5", "72500")?, 0)??);
    let request = kr_cancel(&parent)?;
    drop(run.cancel(&cancel, &request, 1)??);

    for offset in [2, 3] {
        assert!(
            matches!(run.reconcile(&cancel, offset)?, Observed::Known(ref parent)
            if parent.status == ReconcileStatus::Closed && parent.open_remaining.value() == "0"
                && parent.cumulative_filled.value() == "5")
        );
        let link = run.link(&cancel)?;
        assert_eq!(link.link_state, CancelLinkState::SupersededParentClosed);
        assert!(link
            .closed_evidence
            .is_some_and(|evidence| evidence.starts_with("parent_closed:")));
        let record = run
            .ledger
            .record_for(&cancel)
            .ok_or("missing cancel record")?;
        assert!(matches!(record.state, LedgerState::Accepted { .. }));
        assert!(record.reconciled.is_none());
    }
    assert!(matches!(
        run.cancel(&cancel, &request, 4)??,
        LsCancelSubmitOutcome::AlreadyRecorded { .. }
    ));
    assert_eq!(server.finish()?.len(), 4);
    Ok(())
}

fn us_cancel(parent: &IntentKey) -> Result<LsCancelOrderRequest, Box<dyn std::error::Error>> {
    Ok(LsCancelOrderRequest {
        original_intent_key: parent.clone(),
        order_id: "8701".to_owned(),
        symbol: "AAPL".to_owned(),
        quantity: Qty::parse("3")?,
        us_venue: Some(LsUsVenue::Nasdaq),
        ord_dt: Some(ORD_DT.to_owned()),
    })
}

#[test]
fn sending_cancel_fences_orders_and_us_history_until_expiry_and_resolution() -> TestResult {
    let setup = MockLsOrderServer::start(vec![ack(AckTr::UsOrderOrCancel, "0008701")])?;
    let mut run = Scenario::new(&setup.origin, Market::Us)?;
    let parent = intent("AAPL", OrderSide::Buy, 510);
    let inflight = intent("AAPL", OrderSide::Buy, 511);
    let next_order = intent("AAPL", OrderSide::Buy, 512);
    let next_cancel = intent("AAPL", OrderSide::Buy, 513);
    let new_order = us_limit_req("AAPL", "5", "190.25", Some(ORD_DT))?;
    drop(run.submit(&parent, &new_order, 0)??);
    assert_eq!(setup.finish()?.len(), 1);
    let cancel = us_cancel(&parent)?;

    let request = CancelClaimRequest {
        claim: ClaimRequest {
            intent_key: inflight.clone(),
            fingerprint: ls_cancel_fingerprint(&run.scope, &inflight, &cancel)?,
            client_order_id: inflight.client_order_id(),
            generation: 1,
            requested_qty: cancel.quantity.clone(),
            order_currency: Currency::new("USD")?,
            claimed_at: instant(FIXED_UNIX_SECS)?,
        },
        parent_key: parent.clone(),
        attribution_mode: CancelAttributionMode::PerCancel,
        lease_secs: Some(120),
    };
    assert_eq!(
        run.runtime
            .block_on(run.ledger.claim_cancel_sending(&request))?,
        ClaimDecision::Claimed { attempt_id: 1 }
    );

    let blocked = MockLsOrderServer::start(vec![])?;
    run.client =
        LsOrderClient::new(write_cfg(&blocked.origin).with_verify_account_before_write(true))?;
    assert_fenced(&run, &next_order, &new_order, &next_cancel, &cancel, 1)?;
    assert_eq!(run.link(&inflight)?.link_state, CancelLinkState::Sending);
    assert_eq!(
        run.runtime.block_on(
            run.ledger
                .expire_stale_sending_for_account(ACCT_REF, instant(FIXED_UNIX_SECS + 120)?,)
        )?,
        std::slice::from_ref(&inflight)
    );
    assert_eq!(run.link(&inflight)?.link_state, CancelLinkState::Sent);
    assert_fenced(&run, &next_order, &new_order, &next_cancel, &cancel, 121)?;
    assert!(blocked.finish()?.is_empty());

    run.ledger
        .resolve_unknown(&inflight, "confirmed_not_sent")?;
    assert_eq!(
        run.link(&inflight)?.link_state,
        CancelLinkState::VoidNotSent
    );
    let resumed = MockLsOrderServer::start(vec![
        ack(AckTr::UsOrderOrCancel, "8702"),
        us_page_done(us_page(json!([(us_row(
            "8701",
            "0",
            ("02", "82", "AAPL", ACCT_REF),
            (5, 0, 5, 0)
        ))]))),
        ack(AckTr::UsOrderOrCancel, "8703"),
    ])?;
    run.client = LsOrderClient::new(write_cfg(&resumed.origin))?;
    assert!(matches!(
        run.submit(&next_order, &new_order, 122)??,
        LsOrderSubmitOutcome::Dispatched {
            outcome: LsOrderDispatchOutcome::Accepted(_),
            ..
        }
    ));
    assert!(matches!(
        run.cancel(&next_cancel, &cancel, 123)??,
        LsCancelSubmitOutcome::Dispatched {
            outcome: LsCancelDispatchOutcome::CancelPendingReconcile { .. },
            ..
        }
    ));
    assert_eq!(resumed.finish()?.len(), 3);
    Ok(())
}

fn assert_fenced(
    run: &Scenario,
    order_key: &IntentKey,
    order: &LsNewOrderRequest,
    cancel_key: &IntentKey,
    cancel: &LsCancelOrderRequest,
    offset: i64,
) -> TestResult {
    assert!(matches!(run.submit(order_key, order, offset)?,
        Err(LsOrderError::LedgerUnavailable { reason }) if reason.contains("frozen")));
    assert!(matches!(run.cancel(cancel_key, cancel, offset)?,
        Err(LsOrderError::LedgerUnavailable { reason }) if reason.contains("frozen")));
    assert!(run.ledger.record_for(order_key).is_none());
    assert!(run.ledger.record_for(cancel_key).is_none());
    Ok(())
}

#[test]
fn history_child_id_collision_across_parent_orders_blocks_attribution() -> TestResult {
    let page = us_page_done(kr_page(
        "",
        json!([
            (kr_row("8901", "0", "005930", (10, 0, 7, 72500, 0))),
            (kr_row("8902", "0", "000660", (10, 0, 7, 132000, 0))),
            (kr_row("9101", "8901", "005930", (3, 0, 0, 0, 3))),
            (kr_row("0009101", "8902", "000660", (3, 0, 0, 0, 3)))
        ]),
    ));
    let server = MockLsOrderServer::start(vec![
        ack(AckTr::KrOrder, "8901"),
        ack(AckTr::KrCancel, "9101"),
        page,
    ])?;
    let run = Scenario::new(&server.origin, Market::Kr)?;
    let parent = intent("005930", OrderSide::Buy, 520);
    let cancel = intent("005930", OrderSide::Buy, 521);
    drop(run.submit(&parent, &kr_limit_req("005930", "10", "72500")?, 0)??);
    drop(run.cancel(&cancel, &kr_cancel(&parent)?, 1)??);
    assert!(matches!(run.reconcile(&cancel, 2)?,
        Observed::Unknown { reason } if reason == "ls_kr_child_cancel_global_conflict"));
    assert_eq!(run.link(&cancel)?.link_state, CancelLinkState::Sent);
    assert_eq!(run.ledger.save_reconcile_calls(), 0);
    assert_eq!(server.finish()?.len(), 3);
    Ok(())
}
