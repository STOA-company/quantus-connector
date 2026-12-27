use crate::wire_fixtures::{kr_ack, us_ack, us_inquiry};
use qb_types::{Currency, Observed, Price, Qty};
use quantus_connector::{
    Broker, BrokerConfig, LedgerState, Market, Mode, NhCancelDispatchOutcome, NhCancelOrderRequest,
    NhCancelSubmitOutcome, NhOrderClient, NhOrderDispatchOutcome, NhOrderError,
    NhOrderSubmitOutcome, NhReconcileTarget, OrderSide, ReconcileStatus,
};
use serde_json::json;

use crate::{
    pg_faithful_ledger::PgFaithfulTestLedger,
    server::{
        cancel_approval, deadline, expect_known, fixed_clock, guard, intent, kr_limit_req,
        ledger_with_gen, nh_scope, order_approval, policy, runtime, unlocked_nh_config,
        us_limit_req, us_unexec_row, CountingFailAfterClock, OrderLoopbackServer, TestResult,
        TEST_ACCOUNT_REF,
    },
};

struct CancelCtx<'a> {
    rt: &'a tokio::runtime::Runtime,
    client: &'a NhOrderClient,
    ledger: &'a PgFaithfulTestLedger,
    clock: &'a qb_types::time::FixedClock,
    pol: &'a quantus_connector::PolicySnapshot,
    kr_sc: &'a quantus_connector::Scope,
    now: qb_types::time::UtcInstant,
}

fn assert_cancel_rejected_as_cancel_target(
    ctx: &CancelCtx<'_>,
    cancel_key: quantus_connector::IntentKey,
    target_key: quantus_connector::IntentKey,
) -> TestResult {
    let req = NhCancelOrderRequest {
        order_id: "mkt:0005002".to_owned(),
        symbol: "005930".to_owned(),
        quantity: Qty::parse("5")?,
        original_intent_key: target_key,
    };
    let app = cancel_approval(ctx.kr_sc, &cancel_key, &req, 1, ctx.now)?;
    let res = ctx.rt.block_on(ctx.client.cancel_order(
        &guard(ctx.pol, &app, &cancel_key, ctx.kr_sc),
        &req,
        ctx.ledger,
        ctx.clock,
        deadline()?,
    ));
    assert!(
        matches!(res, Err(NhOrderError::PreSendRejected { ref reason }) if reason == "nh_cancel_target_is_cancel_record")
    );
    Ok(())
}

fn inv3_replies() -> Result<Vec<crate::server::MockReply>, serde_json::Error> {
    Ok(vec![kr_ack("0005001")?, kr_ack("0005002")?])
}

fn assert_reconcile_cancel_record_rejected(
    ctx: &CancelCtx<'_>,
    origin: &str,
    k_cancel: quantus_connector::IntentKey,
) -> TestResult {
    let broker =
        Broker::read_only(BrokerConfig::new().with_nh(unlocked_nh_config(origin, false)?))?;
    let bad_rec = NhReconcileTarget::kr(
        k_cancel,
        "mkt:0005002",
        "005930",
        OrderSide::Buy,
        Qty::parse("5")?,
        Price::parse("72000", Currency::new("KRW")?)?,
    )
    .with_trade_date("20261127");
    assert!(matches!(
        ctx.rt.block_on(broker.nh_reconcile_order(
            ctx.kr_sc,
            &bad_rec,
            ctx.ledger,
            ctx.clock,
            deadline()?
        ))?,
        Observed::Unknown { ref reason } if reason == "nh_reconcile_cancel_record_forbidden"
    ));
    assert_eq!(ctx.ledger.save_reconcile_calls(), 0);
    Ok(())
}

#[test]
fn invariant_3_cancel_ack_never_passes_as_original_order_target() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(inv3_replies()?)?;
    let client = NhOrderClient::new(unlocked_nh_config(&srv.origin, false)?)?;
    let ledger = ledger_with_gen(1)?;
    let (kr_sc, pol) = (
        nh_scope(Market::Kr, Mode::Demo),
        policy(Market::Kr, Mode::Demo, 1, "10000000")?,
    );

    let k_orig = intent("005930", OrderSide::Buy, 21);
    let req = kr_limit_req(OrderSide::Buy, "5", "72000", None)?;
    let app = order_approval(&kr_sc, &k_orig, &req, 1, now)?;
    rt.block_on(client.submit_order(
        &guard(&pol, &app, &k_orig, &kr_sc),
        &req,
        &ledger,
        &clock,
        deadline()?,
    ))?;

    let k_cancel = intent("005930", OrderSide::Buy, 22);
    let c_req = NhCancelOrderRequest {
        order_id: "mkt:0005001".to_owned(),
        symbol: "005930".to_owned(),
        quantity: Qty::parse("5")?,
        original_intent_key: k_orig,
    };
    let c_app = cancel_approval(&kr_sc, &k_cancel, &c_req, 1, now)?;
    let c_out = rt.block_on(client.cancel_order(
        &guard(&pol, &c_app, &k_cancel, &kr_sc),
        &c_req,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(
        matches!(c_out, NhCancelSubmitOutcome::Dispatched { outcome: NhCancelDispatchOutcome::CancelPendingReconcile { ref cancel_order_id, .. }, .. } if cancel_order_id == "mkt:0005002")
    );
    let cancel_rec = ledger.record_for(&k_cancel).ok_or("missing")?;
    assert!(cancel_rec.client_order_id.starts_with("nh-cxl-"));
    assert!(
        matches!(cancel_rec.state, LedgerState::Accepted { ref vendor_id, .. } if vendor_id == "cancel:mkt:0005002")
    );
    assert_eq!(ledger.unresolved_unknown_count(TEST_ACCOUNT_REF), 0);

    let ctx = CancelCtx {
        rt: &rt,
        client: &client,
        ledger: &ledger,
        clock: &clock,
        pol: &pol,
        kr_sc: &kr_sc,
        now,
    };
    assert_cancel_rejected_as_cancel_target(
        &ctx,
        intent("005930", OrderSide::Buy, 23),
        k_cancel.clone(),
    )?;
    let k_seeded = intent("005930", OrderSide::Buy, 24);
    ledger.seed_accepted(&k_seeded, "cancel:mkt:0005002", "5", "KRW", now)?;
    assert_cancel_rejected_as_cancel_target(&ctx, intent("005930", OrderSide::Buy, 25), k_seeded)?;
    assert_reconcile_cancel_record_rejected(&ctx, &srv.origin, k_cancel)?;

    let seen = srv.finish()?;
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen.get(1)
            .ok_or("missing")?
            .json_body()?
            .pointer("/Input_0/org_mkt_orr_no"),
        Some(&json!(5001))
    );
    Ok(())
}

#[test]
fn invariant_4_single_post_ack_clock_call_no_second_clock_freeze() -> TestResult {
    let (_, now) = fixed_clock()?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(vec![kr_ack("0006001")?, kr_ack("0006002")?])?;
    let client = NhOrderClient::new(unlocked_nh_config(&srv.origin, false)?)?;
    let ledger = ledger_with_gen(1)?;
    let (kr_sc, pol) = (
        nh_scope(Market::Kr, Mode::Demo),
        policy(Market::Kr, Mode::Demo, 1, "10000000")?,
    );

    let submit_clock = CountingFailAfterClock::new(now, 2);
    let k1 = intent("005930", OrderSide::Buy, 31);
    let req = kr_limit_req(OrderSide::Buy, "2", "72000", None)?;
    let app = order_approval(&kr_sc, &k1, &req, 1, now)?;
    let sub = rt.block_on(client.submit_order(
        &guard(&pol, &app, &k1, &kr_sc),
        &req,
        &ledger,
        &submit_clock,
        deadline()?,
    ))?;
    assert!(
        matches!(sub, NhOrderSubmitOutcome::Dispatched { outcome: NhOrderDispatchOutcome::Accepted(ref r), .. } if r.order_id == "mkt:0006001")
    );
    assert_eq!(
        (
            submit_clock.calls(),
            ledger.unresolved_unknown_count(TEST_ACCOUNT_REF)
        ),
        (2, 0)
    );

    let cancel_clock = CountingFailAfterClock::new(now, 2);
    let k2 = intent("005930", OrderSide::Buy, 32);
    let c_req = NhCancelOrderRequest {
        order_id: "mkt:0006001".to_owned(),
        symbol: "005930".to_owned(),
        quantity: Qty::parse("2")?,
        original_intent_key: k1,
    };
    let c_app = cancel_approval(&kr_sc, &k2, &c_req, 1, now)?;
    let c_out = rt.block_on(client.cancel_order(
        &guard(&pol, &c_app, &k2, &kr_sc),
        &c_req,
        &ledger,
        &cancel_clock,
        deadline()?,
    ))?;
    assert!(
        matches!(c_out, NhCancelSubmitOutcome::Dispatched { outcome: NhCancelDispatchOutcome::CancelPendingReconcile { ref cancel_order_id, .. }, .. } if cancel_order_id == "mkt:0006002")
    );
    assert_eq!((cancel_clock.calls(), srv.finish()?.len()), (2, 2));
    Ok(())
}

fn us_e2e_replies() -> Result<Vec<crate::server::MockReply>, serde_json::Error> {
    Ok(vec![
        us_ack("0007001")?,
        us_inquiry(&[us_unexec_row("0007001", "3", "1", "0", "2")])?,
        us_ack("0007002")?,
        us_inquiry(&[us_unexec_row("0007001", "3", "1", "2", "0")])?,
    ])
}

#[test]
fn us_submit_partial_cancel_and_cancel_closed_reconcile_e2e() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(us_e2e_replies()?)?;
    let client = NhOrderClient::new(unlocked_nh_config(&srv.origin, true)?)?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_nh(unlocked_nh_config(&srv.origin, true)?))?;
    let ledger = ledger_with_gen(1)?;
    let (us_sc, pol) = (
        nh_scope(Market::Us, Mode::Demo),
        policy(Market::Us, Mode::Demo, 1, "100000")?,
    );

    let k_buy = intent("AAPL", OrderSide::Buy, 41);
    let req = us_limit_req("AAPL", OrderSide::Buy, "3", "185.50")?;
    let app = order_approval(&us_sc, &k_buy, &req, 1, now)?;
    rt.block_on(client.submit_order(
        &guard(&pol, &app, &k_buy, &us_sc),
        &req,
        &ledger,
        &clock,
        deadline()?,
    ))?;

    let target =
        NhReconcileTarget::us(k_buy.clone(), "us:0007001", "AAPL").with_trade_date("20261127");
    let open = expect_known(
        rt.block_on(broker.nh_reconcile_order(&us_sc, &target, &ledger, &clock, deadline()?))?,
        "Open US",
    )?;
    assert_eq!(
        (
            open.vendor_id.as_str(),
            open.status,
            open.open_remaining.value().as_str()
        ),
        ("us:0007001", ReconcileStatus::Open, "2")
    );

    let k_can = intent("AAPL", OrderSide::Buy, 42);
    let c_req = NhCancelOrderRequest {
        order_id: "us:0007001".to_owned(),
        symbol: "AAPL".to_owned(),
        quantity: Qty::parse("2")?,
        original_intent_key: k_buy,
    };
    let c_app = cancel_approval(&us_sc, &k_can, &c_req, 1, now)?;
    rt.block_on(client.cancel_order(
        &guard(&pol, &c_app, &k_can, &us_sc),
        &c_req,
        &ledger,
        &clock,
        deadline()?,
    ))?;

    let closed = expect_known(
        rt.block_on(broker.nh_reconcile_order(&us_sc, &target, &ledger, &clock, deadline()?))?,
        "Closed US",
    )?;
    assert_eq!(
        (closed.vendor_id.as_str(), closed.status),
        ("us:0007001", ReconcileStatus::Closed)
    );
    assert_eq!(
        (
            closed.cumulative_filled.value().as_str(),
            closed.confirmed_cancelled.value().as_str(),
            closed.open_remaining.value().as_str()
        ),
        ("1", "2", "0")
    );
    assert_eq!(ledger.save_reconcile_calls(), 2);
    assert_eq!(
        srv.finish()?
            .get(2)
            .ok_or("missing")?
            .json_body()?
            .pointer("/Input_0/org_orr_no"),
        Some(&json!(7001))
    );
    Ok(())
}
