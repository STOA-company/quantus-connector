//! Cumulative attribution, parent closure, and durable account fencing through the KB client.
use qb_types::{time::FixedClock, Observed};
use quantus_connector::{
    kb_cancel_fingerprint, Broker, BrokerConfig, CancelAttributionMode, CancelClaimRequest,
    CancelLedgerPort, CancelLinkState, ClaimDecision, ClaimRequest, IntentKey,
    KbCancelDispatchOutcome, KbCancelOrderRequest, KbCancelSubmitOutcome, KbNewOrderRequest,
    KbOrderClient, KbOrderDispatchOutcome, KbOrderError, KbOrderSubmitOutcome, KbUsVenue,
    LedgerState, MarkCancelSentRequest, Market, Mode, OrderSide, ReconcileStatus,
};
use tokio::runtime::Runtime;

use super::WriteEnv;
use crate::fixtures::{kr_list, us_list, KrCancelAck, KrDayOrder, KrOrderAck, UsDayOrder};
use crate::server::pg_ledger::{PgFaithfulTestLedger, ERR_ACCOUNT_FROZEN_UNKNOWN};
use crate::server::{
    clock_at, deadline, intent_key, kb_ok, kr_write_cfg, policy, price, qty, runtime, scope,
    us_write_cfg, MockKbOrderServer, MockReply, TestResult, TEST_ACCOUNT,
};

fn us_tcp_drop_replies() -> Vec<MockReply> {
    let one = us_list(vec![
        UsDayOrder::parent("0009010", "6.000000", "0.000000", "3.000000", "190.250000"),
        UsDayOrder::confirmed_cancel("0009011", "0009010", "3.000000"),
    ]);
    let two = us_list(vec![
        UsDayOrder::parent("0009010", "6.000000", "0.000000", "0.000000", "190.250000"),
        UsDayOrder::confirmed_cancel("0009011", "0009010", "3.000000"),
        UsDayOrder::confirmed_cancel("0009012", "0009010", "3.000000"),
    ]);
    vec![
        kb_ok(one.clone()),
        kb_ok(one.clone()),
        kb_ok(one.clone()),
        MockReply::DropTcp,
        kb_ok(one),
        kb_ok(two),
    ]
}

#[test]
fn cumulative_cancels_consume_sequentially_without_reusing_prior_evidence() -> TestResult {
    let (rt, dl) = (runtime()?, deadline()?);
    let ((_, t0), (clk1, _), (clk2, _), (clk3, _)) =
        (clock_at(0)?, clock_at(10)?, clock_at(20)?, clock_at(30)?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;
    let us_orig = intent_key("AAPL", OrderSide::Buy, 520);
    ledger.seed_accepted(&us_orig, "0009010", "6", "USD", t0)?;
    let srv = MockKbOrderServer::start(us_tcp_drop_replies())?;
    let client = KbOrderClient::new(us_write_cfg(&srv.origin, true))?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(us_write_cfg(&srv.origin, true)))?;
    let (sc, pol) = (
        scope(Market::Us, Mode::Demo),
        policy(Market::Us, Mode::Demo, 1, t0)?,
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
    // Record an earlier partial cancellation via the port. The current US wire path
    // can only request the full remainder, so it cannot originate that historical leg.
    let cancel_key_1 = intent_key("AAPL", OrderSide::Buy, 519);
    let cancel_req_1 = KbCancelOrderRequest::new(us_orig.clone(), "AAPL", "0009010", qty("3")?)
        .with_us_venue(KbUsVenue::Nasdaq);
    let attempt_id = seed_cumulative_claim(&env, &cancel_key_1, &cancel_req_1)?;
    rt.block_on(ledger.mark_cancel_sent(
        &cancel_key_1,
        &MarkCancelSentRequest {
            attempt_id,
            vendor_id: "cancel:0009011".to_owned(),
            accepted_qty: qty("3")?,
            observed_at: t0,
        },
    ))?;
    assert!(matches!(
        env.rec_cancel(&cancel_key_1, &us_orig, "0009010", "AAPL", &clk1)?,
        Observed::Known(ref s) if s.confirmed_cancelled == qty("3")? && s.open_remaining == qty("3")?
    ));
    assert_consumed(&rt, &ledger, &cancel_key_1, "3")?;
    let cancel_key_2 = intent_key("AAPL", OrderSide::Buy, 521);
    let cancel_req_2 = KbCancelOrderRequest::new(us_orig.clone(), "AAPL", "0009010", qty("3")?)
        .with_us_venue(KbUsVenue::Nasdaq);
    assert!(matches!(
        env.cancel_order(&cancel_key_2, &cancel_req_2, Some(KbUsVenue::Nasdaq), &clk1)?,
        KbCancelSubmitOutcome::Dispatched {
            outcome: KbCancelDispatchOutcome::Unknown { .. },
            ..
        }
    ));
    assert_eq!(
        env.rec_cancel(&cancel_key_2, &us_orig, "0009010", "AAPL", &clk2)?,
        Observed::Unknown {
            reason: "kb_cancel_reconcile_insufficient_new_cancel_evidence".to_owned()
        }
    );
    assert_unattributed_and_frozen(&env, &cancel_key_2, &clk2)?;
    assert!(matches!(
        env.rec_cancel(&cancel_key_2, &us_orig, "0009010", "AAPL", &clk3)?,
        Observed::Known(ref s) if s.vendor_id == "0009010"
            && s.status == ReconcileStatus::Closed && s.confirmed_cancelled == qty("6")?
    ));
    assert_consumed(&rt, &ledger, &cancel_key_1, "3")?;
    assert_consumed(&rt, &ledger, &cancel_key_2, "3")?;
    assert_eq!(srv.finish()?.len(), 6);
    Ok(())
}

pub(super) fn assert_consumed(
    rt: &Runtime,
    ledger: &PgFaithfulTestLedger,
    key: &IntentKey,
    amount: &str,
) -> TestResult {
    let link = rt
        .block_on(ledger.load_cancel_link(key))?
        .ok_or("missing consumed cancel link")?;
    assert_eq!(link.attribution_mode, CancelAttributionMode::Cumulative);
    assert_eq!(link.link_state, CancelLinkState::Consumed);
    assert_eq!(link.broker_cancel_id, None);
    assert_eq!(link.lease_until, None);
    assert_eq!(link.consumed_qty, qty(amount)?);
    assert_eq!(
        ledger.record_for(key).and_then(|record| record.reconciled),
        None
    );
    Ok(())
}

#[test]
fn filled_parent_supersedes_sent_cancel_and_preserves_accepted_receipt() -> TestResult {
    let (rt, dl) = (runtime()?, deadline()?);
    let ((clk0, t0), (clk1, _)) = (clock_at(0)?, clock_at(10)?);
    let ledger = PgFaithfulTestLedger::new();
    let parent = intent_key("005930", OrderSide::Buy, 530);
    ledger.seed_accepted(&parent, "0009030", "3", "KRW", t0)?;
    let open = kr_list(vec![KrDayOrder::parent("0009030", "3", "0", "3")]);
    let srv = MockKbOrderServer::start(vec![
        kb_ok(open.clone()),
        kb_ok(open),
        kb_ok(KrCancelAck::new("0009030", "0009031")),
        kb_ok(kr_list(vec![KrDayOrder::parent("0009030", "3", "3", "0")])),
    ])?;
    let client = KbOrderClient::new(kr_write_cfg(&srv.origin))?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(kr_write_cfg(&srv.origin)))?;
    let (sc, pol) = (
        scope(Market::Kr, Mode::Demo),
        policy(Market::Kr, Mode::Demo, 1, t0)?,
    );
    let runner = WriteEnv {
        rt: &rt,
        client: &client,
        broker: &broker,
        ledger: &ledger,
        sc: &sc,
        pol: &pol,
        approved_at: t0,
        dl,
    };
    let cancel = intent_key("005930", OrderSide::Buy, 531);
    let request = KbCancelOrderRequest::new(parent.clone(), "005930", "0009030", qty("3")?);
    assert!(matches!(
        runner.cancel_order(&cancel, &request, None, &clk0)?,
        KbCancelSubmitOutcome::Dispatched {
            outcome: KbCancelDispatchOutcome::CancelPendingReconcile { .. },
            ..
        }
    ));
    let sent = rt
        .block_on(ledger.load_cancel_link(&cancel))?
        .ok_or("missing sent link")?;
    assert_eq!(sent.link_state, CancelLinkState::Sent);
    assert_eq!(sent.lease_until, None);
    assert_eq!(sent.broker_cancel_id, None);
    let reconciled = runner.rec_cancel(&cancel, &parent, "0009030", "005930", &clk1)?;
    assert!(matches!(
        reconciled,
        Observed::Known(ref snapshot)
            if snapshot.status == ReconcileStatus::Closed
                && snapshot.open_remaining == qty("0")?
                && snapshot.cumulative_filled == qty("3")?
                && snapshot.confirmed_cancelled == qty("0")?
    ));
    assert_eq!(
        runner.rec_cancel(&cancel, &parent, "0009030", "005930", &clk1)?,
        reconciled
    );
    let link = rt
        .block_on(ledger.load_cancel_link(&cancel))?
        .ok_or("missing closed link")?;
    assert_eq!(link.link_state, CancelLinkState::SupersededParentClosed);
    assert_eq!(link.consumed_qty, qty("0")?);
    assert!(link
        .closed_evidence
        .is_some_and(|e| e.starts_with("parent_closed:")));
    let record = ledger.record_for(&cancel).ok_or("missing cancel record")?;
    assert!(matches!(record.state, LedgerState::Accepted { .. }));
    assert_eq!(record.reconciled, None);
    assert_eq!(ledger.save_reconcile_calls(), 1);
    assert_eq!(srv.finish()?.len(), 4);
    Ok(())
}

#[test]
fn inflight_cancel_and_expired_unknown_block_all_http_until_resolution() -> TestResult {
    let (rt, dl) = (runtime()?, deadline()?);
    let ((_, t0), (clk1, _), (after_expiry, expiry)) = (clock_at(0)?, clock_at(1)?, clock_at(121)?);
    let ledger = PgFaithfulTestLedger::new();
    let parent = intent_key("005930", OrderSide::Buy, 540);
    ledger.seed_accepted(&parent, "0009040", "3", "KRW", t0)?;
    let (sc, pol) = (
        scope(Market::Kr, Mode::Demo),
        policy(Market::Kr, Mode::Demo, 1, t0)?,
    );
    let cancel = KbCancelOrderRequest::new(parent, "005930", "0009040", qty("3")?);
    let sending = intent_key("005930", OrderSide::Buy, 541);
    let open = kr_list(vec![KrDayOrder::parent("0009040", "3", "0", "3")]);
    let srv = MockKbOrderServer::start(vec![
        kb_ok(KrOrderAck::new("0009041", "1")),
        kb_ok(open.clone()),
        kb_ok(open),
        kb_ok(KrCancelAck::new("0009040", "0009042")),
    ])?;
    let client = KbOrderClient::new(kr_write_cfg(&srv.origin))?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(kr_write_cfg(&srv.origin)))?;
    let runner = WriteEnv {
        rt: &rt,
        client: &client,
        broker: &broker,
        ledger: &ledger,
        sc: &sc,
        pol: &pol,
        approved_at: t0,
        dl,
    };
    seed_cumulative_claim(&runner, &sending, &cancel)?;
    let next_order = intent_key("005930", OrderSide::Buy, 542);
    let next_cancel = intent_key("005930", OrderSide::Buy, 543);
    let order =
        KbNewOrderRequest::limit("005930", OrderSide::Buy, qty("1")?, price("70000", "KRW")?);

    let check_frozen = |clock| {
        assert_frozen(
            &runner,
            &srv,
            &next_order,
            &order,
            &next_cancel,
            &cancel,
            clock,
        )
    };
    check_frozen(&clk1)?;
    assert_eq!(
        rt.block_on(ledger.expire_stale_sending_for_account(TEST_ACCOUNT, expiry))?,
        vec![sending.clone()]
    );
    assert!(ledger
        .record_for(&sending)
        .is_some_and(|record| matches!(record.state, LedgerState::Unknown { .. })));
    check_frozen(&after_expiry)?;
    ledger.resolve_unknown(&sending, "confirmed_not_sent")?;
    let resolved = rt
        .block_on(ledger.load_cancel_link(&sending))?
        .ok_or("missing resolved link")?;
    assert_eq!(resolved.link_state, CancelLinkState::VoidNotSent);
    assert_dispatch_resumed(
        &runner,
        &next_order,
        &order,
        &next_cancel,
        &cancel,
        &after_expiry,
    )?;
    let requests = srv.finish()?;
    assert_eq!(
        requests
            .iter()
            .filter_map(|req| req.tr())
            .collect::<Vec<_>>(),
        ["ssam1802", "ssqm2341", "ssqm2341", "ssam1806"]
    );
    Ok(())
}

fn seed_cumulative_claim(
    env: &WriteEnv<'_>,
    key: &IntentKey,
    cancel: &KbCancelOrderRequest,
) -> Result<u64, Box<dyn std::error::Error>> {
    let claim = CancelClaimRequest {
        claim: ClaimRequest {
            intent_key: key.clone(),
            fingerprint: kb_cancel_fingerprint(env.sc, key, cancel, cancel.us_venue)?,
            client_order_id: format!("kb-cxl-{}", key.client_order_id()),
            requested_qty: cancel.quantity.clone(),
            order_currency: env.pol.max_notional.currency().clone(),
            generation: env.pol.generation,
            claimed_at: env.approved_at,
        },
        parent_key: cancel.original_intent_key.clone(),
        attribution_mode: CancelAttributionMode::Cumulative,
        lease_secs: None,
    };
    match env.rt.block_on(env.ledger.claim_cancel_sending(&claim))? {
        ClaimDecision::Claimed { attempt_id } => Ok(attempt_id),
        ClaimDecision::AlreadyClaimed(_)
        | ClaimDecision::Conflict { .. }
        | ClaimDecision::GenerationMismatch { .. } => Err("cancel claim was not acquired".into()),
    }
}

fn assert_unattributed_and_frozen(
    env: &WriteEnv<'_>,
    cancel_key: &IntentKey,
    clock: &FixedClock,
) -> TestResult {
    assert_eq!(env.ledger.save_reconcile_calls(), 2);
    let pending = env
        .rt
        .block_on(env.ledger.load_cancel_link(cancel_key))?
        .ok_or("missing second cancel link")?;
    assert_eq!(pending.link_state, CancelLinkState::Sent);
    assert_eq!(pending.consumed_qty, qty("0")?);
    assert!(env
        .ledger
        .resolve_unknown(cancel_key, "reconciled_closed")
        .is_err());
    let next_key = intent_key("AAPL", OrderSide::Buy, 522);
    let next_req =
        KbNewOrderRequest::limit("AAPL", OrderSide::Buy, qty("1")?, price("190.25", "USD")?)
            .with_us_venue(KbUsVenue::Nasdaq);
    assert_eq!(
        env.submit_order(&next_key, &next_req, Some(KbUsVenue::Nasdaq), clock),
        Err(KbOrderError::LedgerUnavailable {
            reason: ERR_ACCOUNT_FROZEN_UNKNOWN.to_owned()
        })
    );
    Ok(())
}

fn assert_frozen(
    env: &WriteEnv<'_>,
    server: &MockKbOrderServer,
    order_key: &IntentKey,
    order: &KbNewOrderRequest,
    cancel_key: &IntentKey,
    cancel: &KbCancelOrderRequest,
    clock: &FixedClock,
) -> TestResult {
    assert_eq!(
        env.submit_order(order_key, order, None, clock),
        Err(KbOrderError::LedgerUnavailable {
            reason: ERR_ACCOUNT_FROZEN_UNKNOWN.to_owned()
        })
    );
    assert_eq!(
        env.cancel_order(cancel_key, cancel, None, clock),
        Err(KbOrderError::LedgerUnavailable {
            reason: "account frozen pending resolution of unknown order intent".to_owned()
        })
    );
    assert_eq!(server.request_count()?, 0);
    assert!(env.ledger.record_for(order_key).is_none());
    assert!(env
        .rt
        .block_on(env.ledger.load_cancel_link(cancel_key))?
        .is_none());
    Ok(())
}

fn assert_dispatch_resumed(
    env: &WriteEnv<'_>,
    order_key: &IntentKey,
    order: &KbNewOrderRequest,
    cancel_key: &IntentKey,
    cancel: &KbCancelOrderRequest,
    clock: &FixedClock,
) -> TestResult {
    assert!(matches!(
        env.submit_order(order_key, order, None, clock)?,
        KbOrderSubmitOutcome::Dispatched {
            outcome: KbOrderDispatchOutcome::Accepted(_),
            ..
        }
    ));
    assert!(matches!(
        env.cancel_order(cancel_key, cancel, None, clock)?,
        KbCancelSubmitOutcome::Dispatched {
            outcome: KbCancelDispatchOutcome::CancelPendingReconcile { .. },
            ..
        }
    ));
    Ok(())
}
