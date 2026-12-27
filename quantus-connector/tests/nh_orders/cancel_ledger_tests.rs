use qb_types::{
    time::{FixedClock, UtcInstant},
    Currency, Qty,
};
use quantus_connector::{
    nh_cancel_fingerprint, Broker, BrokerConfig, CancelAttributionMode, CancelClaimRequest,
    CancelLedgerPort, CancelLinkRecord, CancelLinkState, ClaimDecision, ClaimRequest, IntentKey,
    LedgerState, Market, Mode, NhCancelDispatchOutcome, NhCancelOrderRequest,
    NhCancelReconcileTarget, NhCancelSubmitOutcome, NhEnv, NhOrderClient, NhOrderDispatchOutcome,
    NhOrderError, NhOrderSubmitOutcome, NhReconcileTarget, OrderSide, PolicySnapshot, ReadOnly,
    ReconcileSnapshot, ReconcileStatus, Scope, DEFAULT_CANCEL_LEASE_SECS,
};

use crate::{
    fixtures::FIXED_UNIX_SECS,
    pg_faithful_ledger::{PgFaithfulTestLedger, ERR_ACCOUNT_FROZEN_UNKNOWN},
    server::{
        cancel_approval, deadline, expect_known, fixed_clock, guard, instant_at, intent,
        kr_limit_req, ledger_with_gen, nh_scope, order_approval, policy, runtime,
        unlocked_nh_config, MockReply, OrderLoopbackServer, TestResult, TEST_ACCOUNT_REF,
    },
    wire_fixtures::{kr_ack, kr_inquiry, kr_parent_row},
};

type TestValue<T> = Result<T, Box<dyn std::error::Error>>;
const PARENT_ID: &str = "mkt:0008101";

struct Scenario {
    server: OrderLoopbackServer,
    client: NhOrderClient,
    broker: Broker<ReadOnly>,
    ledger: PgFaithfulTestLedger,
    clock: FixedClock,
    now: UtcInstant,
    scope: Scope,
    policy: PolicySnapshot,
    parent_key: IntentKey,
}

impl Scenario {
    fn new(replies: Vec<MockReply>) -> TestValue<Self> {
        let server = OrderLoopbackServer::start(replies)?;
        let config = unlocked_nh_config(&server.origin, false)?;
        let (clock, now) = fixed_clock()?;
        Ok(Self {
            client: NhOrderClient::new(unlocked_nh_config(&server.origin, false)?)?,
            broker: Broker::read_only(BrokerConfig::new().with_nh(config))?,
            server,
            ledger: ledger_with_gen(1)?,
            clock,
            now,
            scope: nh_scope(Market::Kr, Mode::Demo),
            policy: policy(Market::Kr, Mode::Demo, 1, "10000000")?,
            parent_key: intent("005930", OrderSide::Buy, 1),
        })
    }

    async fn submit(
        &self,
        key: &IntentKey,
    ) -> TestValue<Result<NhOrderSubmitOutcome, NhOrderError>> {
        let request = kr_limit_req(OrderSide::Buy, "10", "72000", None)?;
        let approval = order_approval(&self.scope, key, &request, 1, self.now)?;
        let guard = guard(&self.policy, &approval, key, &self.scope);
        Ok(self
            .client
            .submit_order(&guard, &request, &self.ledger, &self.clock, deadline()?)
            .await)
    }

    fn cancel_request(&self, qty: &str) -> TestValue<NhCancelOrderRequest> {
        Ok(NhCancelOrderRequest {
            order_id: PARENT_ID.to_owned(),
            symbol: "005930".to_owned(),
            quantity: Qty::parse(qty)?,
            original_intent_key: self.parent_key.clone(),
        })
    }

    async fn cancel(
        &self,
        key: &IntentKey,
        qty: &str,
    ) -> TestValue<Result<NhCancelSubmitOutcome, NhOrderError>> {
        let request = self.cancel_request(qty)?;
        let approval = cancel_approval(&self.scope, key, &request, 1, self.now)?;
        let guard = guard(&self.policy, &approval, key, &self.scope);
        Ok(self
            .client
            .cancel_order(&guard, &request, &self.ledger, &self.clock, deadline()?)
            .await)
    }

    async fn reconcile(&self, cancel_key: &IntentKey) -> TestValue<ReconcileSnapshot> {
        let parent = NhReconcileTarget::kr(
            self.parent_key.clone(),
            PARENT_ID,
            "005930",
            OrderSide::Buy,
            Qty::parse("10")?,
            kr_limit_req(OrderSide::Buy, "10", "72000", None)?
                .price
                .ok_or("missing price")?,
        );
        let target = NhCancelReconcileTarget::new(cancel_key.clone(), parent);
        expect_known(
            self.broker
                .nh_reconcile_unknown_cancel(
                    &self.scope,
                    &target,
                    &self.ledger,
                    &self.clock,
                    deadline()?,
                )
                .await?,
            "parent inquiry for cancel",
        )
    }

    async fn link(&self, key: &IntentKey) -> TestValue<CancelLinkRecord> {
        self.ledger
            .load_cancel_link(key)
            .await?
            .ok_or_else(|| "missing cancel link".into())
    }
}

fn assert_order_accepted(outcome: NhOrderSubmitOutcome, order_id: &str) {
    assert!(matches!(
        outcome,
        NhOrderSubmitOutcome::Dispatched { outcome: NhOrderDispatchOutcome::Accepted(receipt), record: Some(_), .. }
        if receipt.order_id == order_id
    ));
}

fn assert_cancel_accepted(outcome: NhCancelSubmitOutcome) {
    assert!(matches!(
        outcome,
        NhCancelSubmitOutcome::Dispatched {
            outcome: NhCancelDispatchOutcome::CancelPendingReconcile { .. },
            record: Some(record), ..
        } if matches!(record.state, LedgerState::Accepted { .. })
    ));
}

#[test]
fn two_sequential_cancels_consume_only_their_cumulative_delta() -> TestResult {
    runtime()?.block_on(async {
        let mut scenario = Scenario::new(vec![
            kr_ack("0008101")?,
            kr_ack("0008102")?,
            kr_inquiry(&[kr_parent_row(
                "0018101",
                Some("0008101"),
                "72000",
                ["10", "1", "2", "7"],
            )])?,
            kr_ack("0008103")?,
            kr_inquiry(&[kr_parent_row(
                "0018101",
                Some("0008101"),
                "72000",
                ["10", "1", "5", "4"],
            )])?,
        ])?;
        assert_order_accepted(scenario.submit(&scenario.parent_key).await??, PARENT_ID);
        let keys = [
            intent("005930", OrderSide::Buy, 2),
            intent("005930", OrderSide::Buy, 3),
        ];
        for (key, qty, cumulative, elapsed_secs) in
            [(&keys[0], "2", "2", 10), (&keys[1], "3", "5", 20)]
        {
            scenario.now = instant_at(FIXED_UNIX_SECS + elapsed_secs)?;
            scenario.clock = FixedClock(scenario.now);
            assert_cancel_accepted(scenario.cancel(key, qty).await??);
            let sent = scenario.link(key).await?;
            assert_eq!(sent.parent_key, scenario.parent_key);
            assert_eq!(sent.attribution_mode, CancelAttributionMode::Cumulative);
            assert_eq!(sent.link_state, CancelLinkState::Sent);
            assert_eq!(sent.lease_until, None);
            let snapshot = scenario.reconcile(key).await?;
            assert_eq!(snapshot.status, ReconcileStatus::Open);
            assert_eq!(snapshot.confirmed_cancelled.value(), cumulative);
            let consumed = scenario.link(key).await?;
            assert_eq!(consumed.link_state, CancelLinkState::Consumed);
            assert_eq!(consumed.consumed_qty.value(), qty);
            assert_eq!(consumed.broker_cancel_id, None);
            assert!(scenario
                .ledger
                .record_for(key)
                .ok_or("missing cancel intent")?
                .reconciled
                .is_none());
        }
        assert_eq!(scenario.link(&keys[0]).await?.consumed_qty.value(), "2");
        assert_eq!(scenario.ledger.save_reconcile_calls(), 2);
        assert_eq!(scenario.server.finish()?.len(), 5);
        Ok(())
    })
}

#[test]
fn fully_filled_parent_supersedes_sent_cancel_and_preserves_acceptance() -> TestResult {
    runtime()?.block_on(async {
        let scenario = Scenario::new(vec![
            kr_ack("0008101")?,
            kr_ack("0008102")?,
            kr_inquiry(&[kr_parent_row(
                "0018101",
                Some("0008101"),
                "72000",
                ["10", "10", "0", "0"],
            )])?,
        ])?;
        assert_order_accepted(scenario.submit(&scenario.parent_key).await??, PARENT_ID);
        let key = intent("005930", OrderSide::Buy, 2);
        assert_cancel_accepted(scenario.cancel(&key, "10").await??);
        assert_eq!(scenario.link(&key).await?.link_state, CancelLinkState::Sent);
        let parent = scenario.reconcile(&key).await?;
        assert_eq!(
            (parent.status, parent.open_remaining.value().as_str()),
            (ReconcileStatus::Closed, "0")
        );
        assert_eq!(parent.cumulative_filled.value(), "10");
        let link = scenario.link(&key).await?;
        assert_eq!(link.link_state, CancelLinkState::SupersededParentClosed);
        assert_eq!(link.consumed_qty.value(), "0");
        assert_eq!(link.broker_cancel_id, None);
        let record = scenario
            .ledger
            .record_for(&key)
            .ok_or("missing cancel intent")?;
        assert!(matches!(record.state, LedgerState::Accepted { .. }));
        assert!(record.reconciled.is_none());
        assert_eq!(scenario.ledger.save_reconcile_calls(), 1);
        assert_eq!(scenario.server.finish()?.len(), 3);
        Ok(())
    })
}

#[test]
fn in_flight_cancel_fences_both_writes_until_expired_and_resolved() -> TestResult {
    runtime()?.block_on(async {
        let mut scenario = Scenario::new(vec![
            kr_ack("0008101")?,
            kr_ack("0008102")?,
            kr_ack("0008103")?,
        ])?;
        assert_order_accepted(scenario.submit(&scenario.parent_key).await??, PARENT_ID);
        let stalled = intent("005930", OrderSide::Buy, 2);
        let request = scenario.cancel_request("2")?;
        let claim = CancelClaimRequest {
            claim: ClaimRequest {
                intent_key: stalled.clone(),
                fingerprint: nh_cancel_fingerprint(&scenario.scope, &stalled, &request)?,
                client_order_id: format!("nh-cxl-{}", stalled.client_order_id()),
                requested_qty: request.quantity,
                order_currency: Currency::new("KRW")?,
                generation: 1,
                claimed_at: scenario.now,
            },
            parent_key: scenario.parent_key.clone(),
            attribution_mode: CancelAttributionMode::Cumulative,
            lease_secs: None,
        };
        assert!(matches!(
            scenario.ledger.claim_cancel_sending(&claim).await?,
            ClaimDecision::Claimed { .. }
        ));
        assert_eq!(
            scenario.link(&stalled).await?.link_state,
            CancelLinkState::Sending
        );
        let order_key = intent("005930", OrderSide::Buy, 3);
        let cancel_key = intent("005930", OrderSide::Buy, 4);
        assert_both_frozen(&scenario, &order_key, &cancel_key).await?;

        scenario.now = instant_at(FIXED_UNIX_SECS + i64::try_from(DEFAULT_CANCEL_LEASE_SECS)?)?;
        scenario.clock = FixedClock(scenario.now);
        assert_eq!(
            scenario
                .ledger
                .expire_stale_sending_for_account(TEST_ACCOUNT_REF, scenario.now)
                .await?,
            vec![stalled.clone()],
        );
        assert!(matches!(
            scenario.ledger.record_for(&stalled).ok_or("missing expired intent")?.state,
            LedgerState::Unknown { ref reason, .. } if reason == "sending_lease_expired"
        ));
        assert_both_frozen(&scenario, &order_key, &cancel_key).await?;
        scenario
            .ledger
            .resolve_unknown(&stalled, "confirmed_not_sent")?;
        assert_eq!(
            scenario.link(&stalled).await?.link_state,
            CancelLinkState::VoidNotSent
        );
        assert_eq!(
            scenario.ledger.unresolved_unknown_count(TEST_ACCOUNT_REF),
            0
        );
        assert_order_accepted(scenario.submit(&order_key).await??, "mkt:0008102");
        assert_cancel_accepted(scenario.cancel(&cancel_key, "2").await??);
        assert_eq!(scenario.server.finish()?.len(), 3);
        Ok(())
    })
}

async fn assert_both_frozen(
    scenario: &Scenario,
    order_key: &IntentKey,
    cancel_key: &IntentKey,
) -> TestResult {
    assert!(matches!(
        scenario.submit(order_key).await?,
        Err(NhOrderError::LedgerUnavailable { ref reason }) if reason == ERR_ACCOUNT_FROZEN_UNKNOWN
    ));
    assert!(matches!(
        scenario.cancel(cancel_key, "2").await?,
        Err(NhOrderError::LedgerUnavailable { ref reason })
            if reason == "account frozen pending resolution of unknown order intent"
    ));
    assert!(scenario.ledger.record_for(order_key).is_none());
    assert!(scenario
        .ledger
        .load_cancel_link(cancel_key)
        .await?
        .is_none());
    assert_eq!(scenario.server.seen_count()?, 1);
    Ok(())
}

#[test]
fn ack_storage_failure_preserves_sending_lease_and_does_not_replay() -> TestResult {
    runtime()?.block_on(async {
        let scenario = Scenario::new(vec![kr_ack("0008101")?, kr_ack("0008102")?])?;
        assert_order_accepted(scenario.submit(&scenario.parent_key).await??, PARENT_ID);
        let key = intent("005930", OrderSide::Buy, 2);
        scenario.ledger.inject_fail_next_record_outcome("mark_cancel_sent_failed");
        assert!(matches!(
            scenario.cancel(&key, "2").await??,
            NhCancelSubmitOutcome::Dispatched {
                outcome: NhCancelDispatchOutcome::Unknown { ref reason }, record: None, ..
            } if reason.ends_with("mark_cancel_sent_failed")
        ));
        let link = scenario.link(&key).await?;
        assert_eq!(link.link_state, CancelLinkState::Sending);
        assert!(link.lease_until.is_some());
        assert!(matches!(
            scenario.cancel(&key, "2").await??,
            NhCancelSubmitOutcome::AlreadyRecorded { record } if matches!(record.state, LedgerState::Sending)
        ));
        assert_eq!(scenario.server.finish()?.len(), 2);
        Ok(())
    })
}

#[test]
fn prod_live_and_account_mismatch_block_both_writes_before_http() -> TestResult {
    runtime()?.block_on(async {
        let scenario = Scenario::new(vec![])?;
        let mut prod = unlocked_nh_config(&scenario.server.origin, false)?;
        prod.env = NhEnv::Prod;
        assert!(matches!(
            NhOrderClient::new(prod),
            Err(NhOrderError::PreSendRejected { ref reason }) if reason == "nh_live_mode_forbidden"
        ));
        let key = intent("005930", OrderSide::Buy, 2);
        let new_order = kr_limit_req(OrderSide::Buy, "10", "72000", None)?;
        let cancel = scenario.cancel_request("2")?;
        let order_app = order_approval(&scenario.scope, &key, &new_order, 1, scenario.now)?;
        let cancel_app = cancel_approval(&scenario.scope, &key, &cancel, 1, scenario.now)?;
        for (mode, account, expected) in [
            (Mode::Live, TEST_ACCOUNT_REF, "nh_live_mode_forbidden"),
            (Mode::Demo, "different-account", "nh_account_ref_mismatch"),
        ] {
            let scope = Scope {
                mode,
                account_ref: account.to_owned(),
                ..scenario.scope.clone()
            };
            assert!(matches!(
                scenario.client.submit_order(
                    &guard(&scenario.policy, &order_app, &key, &scope),
                    &new_order, &scenario.ledger, &scenario.clock, deadline()?
                ).await,
                Err(NhOrderError::PreSendRejected { ref reason }) if reason == expected
            ));
            assert!(matches!(
                scenario.client.cancel_order(
                    &guard(&scenario.policy, &cancel_app, &key, &scope),
                    &cancel, &scenario.ledger, &scenario.clock, deadline()?
                ).await,
                Err(NhOrderError::PreSendRejected { ref reason }) if reason == expected
            ));
        }
        assert_eq!(scenario.ledger.claim_calls(), 0);
        assert!(scenario.ledger.load_cancel_link(&key).await?.is_none());
        assert_eq!(scenario.server.finish()?.len(), 0);
        Ok(())
    })
}
