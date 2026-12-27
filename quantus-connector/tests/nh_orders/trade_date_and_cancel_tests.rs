use crate::wire_fixtures::{kr_ack_message, kr_inquiry, kr_parent_row, KrInquiryRow};
use qb_types::{
    time::{FixedClock, UtcInstant},
    Currency, Money, Observed, Price, Qty, Secret,
};
use quantus_connector::{
    Broker, BrokerConfig, CancelLedgerPort, CancelLinkState, IntentKey, LedgerState, Market, Mode,
    NhCancelOrderRequest, NhCancelReconcileTarget, NhCancelSubmitOutcome, NhConfig, NhCredentials,
    NhKrVenue, NhOrderClient, NhOrderSubmitOutcome, NhReconcileTarget, OrderSide, PolicySnapshot,
    Product, ReadOnly, ReconcileStatus, Scope, Venue,
};
use serde_json::json;

use crate::{
    pg_faithful_ledger::PgFaithfulTestLedger,
    server::{
        cancel_approval, deadline, expect_known, fixed_clock, guard, instant_at, intent,
        kr_limit_req, ledger_with_gen, nh_scope, order_approval, policy, runtime,
        unlocked_nh_config, MockReply, OrderLoopbackServer, TestResult, TEST_ACCOUNT_NO,
        TEST_ACCOUNT_REF, TEST_APP_KEY, TEST_TOKEN,
    },
};

/// `2026-11-26T15:30:00Z` == `2026-11-27 00:30:00 KST` (UTC date `20261126`, KST date `20261127`).
const KST_20261127_EARLY_UNIX: i64 = 1_795_707_000;
const SECS_PER_DAY: i64 = 86_400;

fn nh_config_with_expiry(origin: &str, expires_at: UtcInstant) -> NhConfig {
    let creds = NhCredentials::new(
        Secret::new(TEST_APP_KEY.to_owned()),
        Secret::new(TEST_TOKEN.to_owned()),
    )
    .with_expires_at(expires_at);
    NhConfig::new(origin, Secret::new(TEST_ACCOUNT_NO.to_owned()), creds)
        .with_bound_account_ref(TEST_ACCOUNT_REF)
        .with_dry_run(false)
}

fn kr_policy_with_expiry(
    expires_at: UtcInstant,
) -> Result<PolicySnapshot, Box<dyn std::error::Error>> {
    Ok(PolicySnapshot {
        account_id: TEST_ACCOUNT_REF.to_owned(),
        venue: Venue::Nh,
        market: Market::Kr,
        product: Product::Spot,
        mode: Mode::Demo,
        generation: 1,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        max_notional: Money::parse("10000000", Currency::new("KRW")?)?,
        expires_at,
    })
}

fn kr_row_dated(
    itg_no: &'static str,
    orr_dt: Option<&'static str>,
    filled: &'static str,
    cancelled: &'static str,
    rem: &'static str,
) -> KrInquiryRow {
    KrInquiryRow {
        orr_dt,
        ..kr_parent_row(itg_no, None, "72000", ["10", filled, cancelled, rem])
    }
}

fn kr_reconcile_target(
    key: IntentKey,
    order_id: &str,
    trade_date: Option<&str>,
) -> Result<NhReconcileTarget, Box<dyn std::error::Error>> {
    let base = NhReconcileTarget::kr(
        key,
        order_id,
        "005930",
        OrderSide::Buy,
        Qty::parse("10")?,
        Price::parse("72000", Currency::new("KRW")?)?,
    );
    Ok(match trade_date {
        Some(dt) => base.with_trade_date(dt),
        None => base,
    })
}

struct R2Ctx<'a> {
    rt: &'a tokio::runtime::Runtime,
    client: &'a NhOrderClient,
    ledger: &'a PgFaithfulTestLedger,
    clock: &'a FixedClock,
    sc: &'a Scope,
    pol: &'a PolicySnapshot,
    now: UtcInstant,
}

fn submit_kr_order(
    ctx: &R2Ctx<'_>,
    seq: u32,
) -> Result<(IntentKey, NhOrderSubmitOutcome), Box<dyn std::error::Error>> {
    let key = intent("005930", OrderSide::Buy, seq);
    let req = kr_limit_req(OrderSide::Buy, "10", "72000", Some(NhKrVenue::Krx))?;
    let app = order_approval(ctx.sc, &key, &req, 1, ctx.now)?;
    let out = ctx.rt.block_on(ctx.client.submit_order(
        &guard(ctx.pol, &app, &key, ctx.sc),
        &req,
        ctx.ledger,
        ctx.clock,
        deadline()?,
    ))?;
    Ok((key, out))
}

fn submit_kr_cancel(
    ctx: &R2Ctx<'_>,
    seq: u32,
    orig_key: IntentKey,
    orig_id: &str,
) -> Result<(IntentKey, NhCancelSubmitOutcome), Box<dyn std::error::Error>> {
    let key = intent("005930", OrderSide::Buy, seq);
    let req = NhCancelOrderRequest {
        order_id: orig_id.to_owned(),
        symbol: "005930".to_owned(),
        quantity: Qty::parse("10")?,
        original_intent_key: orig_key,
    };
    let app = cancel_approval(ctx.sc, &key, &req, 1, ctx.now)?;
    let out = ctx.rt.block_on(ctx.client.cancel_order(
        &guard(ctx.pol, &app, &key, ctx.sc),
        &req,
        ctx.ledger,
        ctx.clock,
        deadline()?,
    ))?;
    Ok((key, out))
}

fn replies() -> Result<Vec<MockReply>, serde_json::Error> {
    Ok(vec![
        kr_ack_message("00000", "0007101", "주문이 정상 접수되었습니다.", None)?,
        MockReply::DropTcp,
        kr_inquiry(&[kr_row_dated("97101", Some("20261126"), "0", "10", "0")])?,
        kr_inquiry(&[kr_row_dated("97101", Some("20261127"), "0", "10", "0")])?,
    ])
}

fn assert_cross_day_blocked(
    ctx: &R2Ctx<'_>,
    broker: &Broker<ReadOnly>,
    srv: &OrderLoopbackServer,
    k_orig: &IntentKey,
    k_cxl: &IntentKey,
) -> TestResult {
    for bad_date in ["20261126", "20261128"] {
        let orig_bad = kr_reconcile_target(k_orig.clone(), "mkt:0007101", Some(bad_date))?;
        assert!(matches!(
            ctx.rt.block_on(broker.nh_reconcile_order(
                ctx.sc,
                &orig_bad,
                ctx.ledger,
                ctx.clock,
                deadline()?
            ))?,
            Observed::Unknown { ref reason } if reason == "nh_kr_reconcile_trade_date_mismatch"
        ));
        let cxl_bad = NhCancelReconcileTarget::new(k_cxl.clone(), orig_bad);
        assert!(matches!(
            ctx.rt.block_on(broker.nh_reconcile_unknown_cancel(
                ctx.sc,
                &cxl_bad,
                ctx.ledger,
                ctx.clock,
                deadline()?
            ))?,
            Observed::Unknown { ref reason } if reason == "nh_kr_reconcile_trade_date_mismatch"
        ));
    }
    assert_eq!(
        (srv.seen_count()?, ctx.ledger.save_reconcile_calls()),
        (2, 0)
    );
    assert!(ctx
        .ledger
        .record_for(k_orig)
        .ok_or("missing orig")?
        .reconciled
        .is_none());
    assert!(ctx
        .ledger
        .record_for(k_cxl)
        .ok_or("missing cxl")?
        .reconciled
        .is_none());
    Ok(())
}

#[test]
fn kr_reconcile_and_cancel_block_cross_day_trade_date_zero_http_zero_save() -> TestResult {
    let now_kst27 = instant_at(KST_20261127_EARLY_UNIX)?;
    let clock_27 = FixedClock(now_kst27);
    let clock_28 = FixedClock(instant_at(KST_20261127_EARLY_UNIX + SECS_PER_DAY)?);
    let exp = instant_at(KST_20261127_EARLY_UNIX + 2 * SECS_PER_DAY)?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(replies()?)?;

    let client = NhOrderClient::new(nh_config_with_expiry(&srv.origin, exp))?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_nh(nh_config_with_expiry(&srv.origin, exp)))?;
    let ledger = ledger_with_gen(1)?;
    let sc = nh_scope(Market::Kr, Mode::Demo);
    let pol = kr_policy_with_expiry(exp)?;
    let ctx = R2Ctx {
        rt: &rt,
        client: &client,
        ledger: &ledger,
        clock: &clock_27,
        sc: &sc,
        pol: &pol,
        now: now_kst27,
    };

    let (k_orig, _) = submit_kr_order(&ctx, 701)?;
    let (k_cxl, _) = submit_kr_cancel(&ctx, 702, k_orig.clone(), "mkt:0007101")?;
    assert_cross_day_blocked(&ctx, &broker, &srv, &k_orig, &k_cxl)?;

    let orig_27 = kr_reconcile_target(k_orig.clone(), "mkt:0007101", Some("20261127"))?;
    assert!(matches!(
        rt.block_on(broker.nh_reconcile_order(&sc, &orig_27, &ledger, &clock_27, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_kr_reconcile_trade_date_mismatch"
    ));
    assert_eq!((srv.seen_count()?, ledger.save_reconcile_calls()), (3, 0));

    let cxl_auto =
        NhCancelReconcileTarget::new(k_cxl, kr_reconcile_target(k_orig, "mkt:0007101", None)?);
    let closed = expect_known(
        rt.block_on(broker.nh_reconcile_unknown_cancel(
            &sc,
            &cxl_auto,
            &ledger,
            &clock_28,
            deadline()?,
        ))?,
        "KST pinned auto trade_date",
    )?;
    assert_eq!(closed.status, ReconcileStatus::Closed);
    let seen = srv.finish()?;
    assert_eq!(seen.len(), 4);
    assert_eq!(
        seen.get(3)
            .ok_or("missing 4th request")?
            .json_body()?
            .pointer("/Input_0/orr_dt"),
        Some(&json!("20261127"))
    );
    Ok(())
}

fn cancel_replies() -> Result<Vec<MockReply>, serde_json::Error> {
    Ok(vec![
        kr_ack_message("00000", "0007301", "정상처리되었습니다.", None)?,
        kr_ack_message("00000", "0007302", "취소 주문이 정상 접수되었습니다.", None)?,
        kr_inquiry(&[kr_row_dated("97301", Some("20261127"), "0", "0", "10")])?,
        kr_inquiry(&[kr_row_dated("97301", Some("20261127"), "0", "10", "0")])?,
    ])
}

fn assert_parent_and_cancel_terminal(
    ctx: &R2Ctx<'_>,
    broker: &Broker<ReadOnly>,
    k_orig: &IntentKey,
    k_cxl: &IntentKey,
) -> TestResult {
    let snap = ctx
        .ledger
        .record_for(k_orig)
        .ok_or("missing parent")?
        .reconciled
        .ok_or("missing parent reconcile snapshot")?;
    assert_eq!(
        (snap.status, snap.open_remaining.value().as_str()),
        (ReconcileStatus::Closed, "0")
    );
    assert!(ctx
        .ledger
        .record_for(k_cxl)
        .ok_or("missing cancel intent")?
        .reconciled
        .is_none());
    let link = ctx
        .rt
        .block_on(ctx.ledger.load_cancel_link(k_cxl))?
        .ok_or("missing cancel link")?;
    assert_eq!(link.link_state, CancelLinkState::Consumed);
    assert_eq!(link.broker_cancel_id, None);
    assert_eq!(ctx.ledger.save_reconcile_calls(), 2);
    let k_other = intent("005930", OrderSide::Buy, 753);
    ctx.ledger
        .seed_accepted(&k_other, "mkt:0007303", "10", "KRW", ctx.now)?;
    let non_cancel = NhCancelReconcileTarget::new(
        k_other,
        kr_reconcile_target(k_orig.clone(), "mkt:0007301", Some("20261127"))?,
    );
    assert!(matches!(
        ctx.rt.block_on(broker.nh_reconcile_unknown_cancel(
            ctx.sc,
            &non_cancel,
            ctx.ledger,
            ctx.clock,
            deadline()?
        ))?,
        Observed::Unknown { ref reason } if reason == "nh_cancel_reconcile_not_cancel_record"
    ));
    Ok(())
}

#[test]
fn accepted_cancel_consumes_closed_parent_evidence() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(cancel_replies()?)?;
    let client = NhOrderClient::new(unlocked_nh_config(&srv.origin, false)?)?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_nh(unlocked_nh_config(&srv.origin, false)?))?;
    let ledger = ledger_with_gen(1)?;
    let sc = nh_scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, "10000000")?;
    let ctx = R2Ctx {
        rt: &rt,
        client: &client,
        ledger: &ledger,
        clock: &clock,
        sc: &sc,
        pol: &pol,
        now,
    };

    let (k_orig, _) = submit_kr_order(&ctx, 751)?;
    let (k_cxl, _) = submit_kr_cancel(&ctx, 752, k_orig.clone(), "mkt:0007301")?;
    let cxl_rec = ledger.record_for(&k_cxl).ok_or("missing accepted cancel")?;
    assert!(cxl_rec.client_order_id.starts_with("nh-cxl-"));
    assert!(matches!(
        &cxl_rec.state,
        LedgerState::Accepted { vendor_id, .. } if vendor_id == "cancel:mkt:0007302"
    ));

    let bad_date = NhCancelReconcileTarget::new(
        k_cxl.clone(),
        kr_reconcile_target(k_orig.clone(), "mkt:0007301", Some("20261126"))?,
    );
    assert!(matches!(
        rt.block_on(broker.nh_reconcile_unknown_cancel(&sc, &bad_date, &ledger, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_kr_reconcile_trade_date_mismatch"
    ));
    assert_eq!((srv.seen_count()?, ledger.save_reconcile_calls()), (2, 0));

    let rec_target = NhCancelReconcileTarget::new(
        k_cxl.clone(),
        kr_reconcile_target(k_orig.clone(), "mkt:0007301", Some("20261127"))?,
    );
    assert!(matches!(
        rt.block_on(broker.nh_reconcile_unknown_cancel(&sc, &rec_target, &ledger, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "nh_cancel_reconcile_attribution_pending"
    ));
    let closed = expect_known(
        rt.block_on(broker.nh_reconcile_unknown_cancel(
            &sc,
            &rec_target,
            &ledger,
            &clock,
            deadline()?,
        ))?,
        "closed parent snapshot",
    )?;
    assert_eq!(
        (
            closed.status,
            closed.vendor_id.as_str(),
            closed.accepted_qty.value().as_str(),
            closed.confirmed_cancelled.value().as_str(),
            closed.open_remaining.value().as_str(),
        ),
        (ReconcileStatus::Closed, "mkt:0007301", "10", "10", "0")
    );
    assert_parent_and_cancel_terminal(&ctx, &broker, &k_orig, &k_cxl)?;
    assert_eq!(srv.finish()?.len(), 4);
    Ok(())
}
