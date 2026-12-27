use crate::wire_fixtures::{kr_ack, kr_inquiry, kr_parent_row, KrInquiryRow};
use qb_types::{Currency, Observed, Price, Qty};
use quantus_connector::{
    Broker, BrokerConfig, IntentKey, LedgerState, Market, Mode, NhCancelDispatchOutcome,
    NhCancelOrderRequest, NhCancelReconcileTarget, NhCancelSubmitOutcome, NhKrVenue, NhOrderClient,
    NhOrderDispatchOutcome, NhOrderError, NhOrderSubmitOutcome, NhReconcileTarget, OrderSide,
    ReconcileStatus,
};
use quantus_connector::{CancelLedgerPort, CancelLinkState};

use crate::{
    pg_faithful_ledger::{
        PgFaithfulTestLedger, ERR_ACCOUNT_FROZEN_UNKNOWN, ERR_INVALID_STATE_TRANSITION,
    },
    server::{
        cancel_approval, deadline, expect_known, fixed_clock, guard, intent, kr_limit_req,
        ledger_with_gen, nh_scope, order_approval, policy, runtime, unlocked_nh_config, MockReply,
        OrderLoopbackServer, TestResult, TEST_ACCOUNT_REF,
    },
};

fn kr_row(
    itg_no: &'static str,
    mkt_no: Option<&'static str>,
    price: &'static str,
    filled: &'static str,
    cancelled: &'static str,
    rem: &'static str,
) -> KrInquiryRow {
    kr_parent_row(itg_no, mkt_no, price, ["10", filled, cancelled, rem])
}

struct R1Ctx<'a> {
    rt: &'a tokio::runtime::Runtime,
    client: &'a NhOrderClient,
    ledger: &'a PgFaithfulTestLedger,
    clock: &'a qb_types::time::FixedClock,
    now: qb_types::time::UtcInstant,
}

fn submit_kr(
    ctx: &R1Ctx<'_>,
    seq: u32,
    qty: &str,
    price: &str,
) -> Result<(IntentKey, NhOrderSubmitOutcome), Box<dyn std::error::Error>> {
    let (sc, pol) = (
        nh_scope(Market::Kr, Mode::Demo),
        policy(Market::Kr, Mode::Demo, 1, "10000000")?,
    );
    let key = intent("005930", OrderSide::Buy, seq);
    let req = kr_limit_req(OrderSide::Buy, qty, price, Some(NhKrVenue::Krx))?;
    let app = order_approval(&sc, &key, &req, 1, ctx.now)?;
    let out = ctx.rt.block_on(ctx.client.submit_order(
        &guard(&pol, &app, &key, &sc),
        &req,
        ctx.ledger,
        ctx.clock,
        deadline()?,
    ))?;
    Ok((key, out))
}

fn cancel_kr(
    ctx: &R1Ctx<'_>,
    seq: u32,
    orig_key: IntentKey,
    orig_id: &str,
) -> Result<(IntentKey, NhCancelSubmitOutcome), Box<dyn std::error::Error>> {
    let (sc, pol) = (
        nh_scope(Market::Kr, Mode::Demo),
        policy(Market::Kr, Mode::Demo, 1, "10000000")?,
    );
    let key = intent("005930", OrderSide::Buy, seq);
    let req = NhCancelOrderRequest {
        order_id: orig_id.to_owned(),
        symbol: "005930".to_owned(),
        quantity: Qty::parse("10")?,
        original_intent_key: orig_key,
    };
    let app = cancel_approval(&sc, &key, &req, 1, ctx.now)?;
    let out = ctx.rt.block_on(ctx.client.cancel_order(
        &guard(&pol, &app, &key, &sc),
        &req,
        ctx.ledger,
        ctx.clock,
        deadline()?,
    ))?;
    Ok((key, out))
}

fn kr_target(
    key: IntentKey,
    order_id: &str,
    price: &str,
) -> Result<NhReconcileTarget, Box<dyn std::error::Error>> {
    Ok(NhReconcileTarget::kr(
        key,
        order_id,
        "005930",
        OrderSide::Buy,
        Qty::parse("10")?,
        Price::parse(price, Currency::new("KRW")?)?,
    )
    .with_trade_date("20261127"))
}

fn replies() -> Result<Vec<MockReply>, serde_json::Error> {
    let two_itg = [
        kr_row("2001", None, "72000", "0", "0", "10"),
        kr_row("2002", None, "72500", "10", "0", "0"),
    ];
    let two_mkt = [
        kr_row("2001", Some("0001001"), "72000", "0", "0", "10"),
        kr_row("2002", Some("0001002"), "72500", "10", "0", "0"),
    ];
    Ok(vec![
        kr_ack("0001001")?,
        kr_inquiry(&two_itg)?,
        kr_inquiry(&two_mkt)?,
        kr_inquiry(&two_mkt)?,
    ])
}

#[test]
fn kr_reconcile_blocks_other_order_by_caller_price_zero_save() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(replies()?)?;
    let client = NhOrderClient::new(unlocked_nh_config(&srv.origin, false)?)?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_nh(unlocked_nh_config(&srv.origin, false)?))?;
    let ledger = ledger_with_gen(1)?;
    let kr_sc = nh_scope(Market::Kr, Mode::Demo);
    let ctx = R1Ctx {
        rt: &rt,
        client: &client,
        ledger: &ledger,
        clock: &clock,
        now,
    };
    let (k_a, _) = submit_kr(&ctx, 101, "10", "72000")?;

    let b_price = kr_target(k_a.clone(), "mkt:0001001", "72500")?;
    assert!(matches!(
        rt.block_on(broker.nh_reconcile_order(&kr_sc, &b_price, &ledger, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_kr_order_linkage_ambiguous"
    ));
    assert!(matches!(
        rt.block_on(broker.nh_reconcile_order(&kr_sc, &b_price, &ledger, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_reconcile_price_mismatch"
    ));
    assert_eq!(ledger.save_reconcile_calls(), 0);
    assert!(ledger
        .record_for(&k_a)
        .ok_or("missing A")?
        .reconciled
        .is_none());

    let direct_a = kr_target(k_a, "mkt:0001001", "72000")?;
    let snap = expect_known(
        rt.block_on(broker.nh_reconcile_order(&kr_sc, &direct_a, &ledger, &clock, deadline()?))?,
        "direct mkt_orr_no match",
    )?;
    assert_eq!(
        (
            snap.vendor_id.as_str(),
            snap.open_remaining.value().as_str()
        ),
        ("mkt:0001001", "10")
    );
    assert_eq!((ledger.save_reconcile_calls(), srv.finish()?.len()), (1, 4));
    Ok(())
}

#[test]
fn normal_cancel_reconcile_allows_next_new_order_on_same_account() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(vec![
        kr_ack("0005101")?,
        kr_ack("0005102")?,
        kr_inquiry(&[kr_row("90511", None, "72000", "0", "10", "0")])?,
        kr_ack("0005103")?,
    ])?;
    let client = NhOrderClient::new(unlocked_nh_config(&srv.origin, false)?)?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_nh(unlocked_nh_config(&srv.origin, false)?))?;
    let ledger = ledger_with_gen(1)?;
    let kr_sc = nh_scope(Market::Kr, Mode::Demo);
    let ctx = R1Ctx {
        rt: &rt,
        client: &client,
        ledger: &ledger,
        clock: &clock,
        now,
    };

    let (k1, _) = submit_kr(&ctx, 201, "10", "72000")?;
    let (_, c_out) = cancel_kr(&ctx, 202, k1.clone(), "mkt:0005101")?;
    assert!(matches!(
        c_out,
        NhCancelSubmitOutcome::Dispatched {
            outcome: NhCancelDispatchOutcome::CancelPendingReconcile { .. },
            ..
        }
    ));
    assert_eq!(ledger.unresolved_unknown_count(TEST_ACCOUNT_REF), 0);

    let closed = expect_known(
        rt.block_on(broker.nh_reconcile_order(
            &kr_sc,
            &kr_target(k1, "mkt:0005101", "72000")?,
            &ledger,
            &clock,
            deadline()?,
        ))?,
        "closed cancelled order",
    )?;
    assert_eq!(
        (closed.status, closed.confirmed_cancelled.value().as_str()),
        (ReconcileStatus::Closed, "10")
    );
    let (_, next) = submit_kr(&ctx, 203, "3", "72100")?;
    assert!(
        matches!(next, NhOrderSubmitOutcome::Dispatched { outcome: NhOrderDispatchOutcome::Accepted(ref rec), .. } if rec.order_id == "mkt:0005103")
    );
    assert_eq!(srv.finish()?.len(), 4);
    Ok(())
}

fn assert_frozen_and_rejects_orig_reconcile_on_cxl(
    ctx: &R1Ctx<'_>,
    broker: &Broker<quantus_connector::ReadOnly>,
    k_cxl: &IntentKey,
) -> TestResult {
    let (kr_sc, pol) = (
        nh_scope(Market::Kr, Mode::Demo),
        policy(Market::Kr, Mode::Demo, 1, "10000000")?,
    );
    let bad = kr_target(k_cxl.clone(), "mkt:0005201", "72000")?;
    assert!(matches!(
        ctx.rt.block_on(broker.nh_reconcile_order(&kr_sc, &bad, ctx.ledger, ctx.clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_reconcile_cancel_record_forbidden"
    ));
    assert_eq!(ctx.ledger.save_reconcile_calls(), 0);
    let k_next = intent("005930", OrderSide::Buy, 303);
    let r_next = kr_limit_req(OrderSide::Buy, "2", "72100", Some(NhKrVenue::Krx))?;
    let a_next = order_approval(&kr_sc, &k_next, &r_next, 1, ctx.now)?;
    assert!(matches!(
        ctx.rt.block_on(ctx.client.submit_order(&guard(&pol, &a_next, &k_next, &kr_sc), &r_next, ctx.ledger, ctx.clock, deadline()?)),
        Err(NhOrderError::LedgerUnavailable { ref reason }) if reason == ERR_ACCOUNT_FROZEN_UNKNOWN
    ));
    assert!(matches!(
        ctx.ledger.resolve_unknown(k_cxl, "reconciled_closed"),
        Err(ref err) if err.reason == ERR_INVALID_STATE_TRANSITION
    ));
    Ok(())
}

#[test]
fn and_unknown_cancel_tcp_drop_blocks_orig_reconcile_and_unfreezes() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(vec![
        kr_ack("0005201")?,
        MockReply::DropTcp,
        kr_inquiry(&[kr_row("90521", None, "72000", "0", "0", "10")])?,
        kr_inquiry(&[kr_row("90521", None, "72000", "0", "10", "0")])?,
        kr_ack("0005202")?,
    ])?;
    let client = NhOrderClient::new(unlocked_nh_config(&srv.origin, false)?)?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_nh(unlocked_nh_config(&srv.origin, false)?))?;
    let ledger = ledger_with_gen(1)?;
    let kr_sc = nh_scope(Market::Kr, Mode::Demo);
    let ctx = R1Ctx {
        rt: &rt,
        client: &client,
        ledger: &ledger,
        clock: &clock,
        now,
    };

    let (k_orig, _) = submit_kr(&ctx, 301, "10", "72000")?;
    let (k_cxl, c_out) = cancel_kr(&ctx, 302, k_orig.clone(), "mkt:0005201")?;
    assert!(matches!(
        c_out,
        NhCancelSubmitOutcome::Dispatched {
            outcome: NhCancelDispatchOutcome::Unknown { .. },
            ..
        }
    ));
    let cxl_rec = ledger.record_for(&k_cxl).ok_or("missing unknown cancel")?;
    assert!(cxl_rec.client_order_id.starts_with("nh-cxl-"));
    assert!(
        matches!(&cxl_rec.state, LedgerState::Unknown { reason, .. } if !reason.contains("cancel"))
    );
    assert_frozen_and_rejects_orig_reconcile_on_cxl(&ctx, &broker, &k_cxl)?;

    let rec_target =
        NhCancelReconcileTarget::new(k_cxl.clone(), kr_target(k_orig, "mkt:0005201", "72000")?);
    assert!(matches!(
        rt.block_on(broker.nh_reconcile_unknown_cancel(&kr_sc, &rec_target, &ledger, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_cancel_reconcile_attribution_pending"
    ));
    let closed = expect_known(
        rt.block_on(broker.nh_reconcile_unknown_cancel(
            &kr_sc,
            &rec_target,
            &ledger,
            &clock,
            deadline()?,
        ))?,
        "closed parent for cancel recovery",
    )?;
    assert_eq!(
        (closed.status, closed.vendor_id.as_str()),
        (ReconcileStatus::Closed, "mkt:0005201")
    );
    let link = rt
        .block_on(ledger.load_cancel_link(&k_cxl))?
        .ok_or("missing cancel link")?;
    assert_eq!(link.link_state, CancelLinkState::Consumed);
    assert_eq!(link.broker_cancel_id, None);
    assert!(ledger
        .record_for(&k_cxl)
        .ok_or("missing cancel intent")?
        .reconciled
        .is_none());
    assert_eq!(ledger.save_reconcile_calls(), 2);
    assert_eq!(ledger.unresolved_unknown_count(TEST_ACCOUNT_REF), 0);

    let (_, next_ok) = submit_kr(&ctx, 303, "2", "72100")?;
    assert!(
        matches!(next_ok, NhOrderSubmitOutcome::Dispatched { outcome: NhOrderDispatchOutcome::Accepted(ref rec), .. } if rec.order_id == "mkt:0005202")
    );
    assert_eq!(srv.finish()?.len(), 5);
    Ok(())
}
