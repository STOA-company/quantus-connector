use crate::wire_fixtures::kr_ack_message;
use qb_types::{
    time::{FixedClock, UtcInstant},
    Qty,
};
use quantus_connector::{
    IntentKey, LedgerState, Market, Mode, NhCancelDispatchOutcome, NhCancelOrderRequest,
    NhCancelSubmitOutcome, NhKrVenue, NhOrderClient, NhOrderDispatchOutcome, NhOrderError,
    NhOrderSubmitOutcome, OrderSide, PolicySnapshot, Scope,
};

use crate::{
    pg_faithful_ledger::{PgFaithfulTestLedger, ERR_ACCOUNT_FROZEN_UNKNOWN},
    server::{
        cancel_approval, deadline, fixed_clock, guard, intent, kr_limit_req, ledger_with_gen,
        nh_scope, order_approval, policy, runtime, unlocked_nh_config, MockReply,
        OrderLoopbackServer, TestResult, TEST_ACCOUNT_REF,
    },
};

struct AckCtx<'a> {
    rt: &'a tokio::runtime::Runtime,
    client: &'a NhOrderClient,
    ledger: &'a PgFaithfulTestLedger,
    clock: &'a FixedClock,
    sc: &'a Scope,
    pol: &'a PolicySnapshot,
    now: UtcInstant,
}

fn submit_kr_order(
    ctx: &AckCtx<'_>,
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
    ctx: &AckCtx<'_>,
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

fn assert_account_frozen(ctx: &AckCtx<'_>, seq: u32) -> TestResult {
    let key = intent("005930", OrderSide::Buy, seq);
    let req = kr_limit_req(OrderSide::Buy, "1", "72000", Some(NhKrVenue::Krx))?;
    let app = order_approval(ctx.sc, &key, &req, 1, ctx.now)?;
    assert!(matches!(
        ctx.rt.block_on(ctx.client.submit_order(
            &guard(ctx.pol, &app, &key, ctx.sc),
            &req,
            ctx.ledger,
            ctx.clock,
            deadline()?,
        )),
        Err(NhOrderError::LedgerUnavailable { ref reason }) if reason == ERR_ACCOUNT_FROZEN_UNKNOWN
    ));
    Ok(())
}

fn replies() -> Result<Vec<MockReply>, serde_json::Error> {
    Ok(vec![
        kr_ack_message("00000", "0007201", "주문이 접수되지 않았습니다", None)?,
        kr_ack_message("00000", "0007202", "주문이 접수되지 않았습니다", None)?,
        kr_ack_message(
            "00000",
            "0007203",
            "정상처리되었습니다.",
            Some("주문이 접수되지 않았습니다"),
        )?,
        kr_ack_message("00000", "0007204", "주문 상태를 확인해 주세요", None)?,
        kr_ack_message("00000", "0007205", "token check pending", None)?,
        kr_ack_message("00000", "0007206", "주문이 정상 접수되었습니다.", None)?,
        kr_ack_message("00000", "0007207", "OK", None)?,
    ])
}

fn assert_order_isolated_unknown(
    rt: &tokio::runtime::Runtime,
    client: &NhOrderClient,
    clock: &FixedClock,
    now: UtcInstant,
    seq: u32,
    expected_reason: &str,
) -> TestResult {
    let sc = nh_scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, "10000000")?;
    let ledger = ledger_with_gen(1)?;
    let ctx = AckCtx {
        rt,
        client,
        ledger: &ledger,
        clock,
        sc: &sc,
        pol: &pol,
        now,
    };
    let (key, out) = submit_kr_order(&ctx, seq)?;
    assert!(matches!(
        out,
        NhOrderSubmitOutcome::Dispatched {
            outcome: NhOrderDispatchOutcome::Unknown { ref reason },
            ..
        } if reason == expected_reason
    ));
    assert!(matches!(
        ledger.record_for(&key).ok_or("missing")?.state,
        LedgerState::Unknown { .. }
    ));
    assert_eq!(ledger.unresolved_unknown_count(TEST_ACCOUNT_REF), 1);
    assert_account_frozen(&ctx, seq + 100)
}

fn assert_cancel_isolated_unknown(
    rt: &tokio::runtime::Runtime,
    client: &NhOrderClient,
    clock: &FixedClock,
    now: UtcInstant,
    seq_pair: (u32, u32),
) -> TestResult {
    let sc = nh_scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, "10000000")?;
    let ledger = ledger_with_gen(1)?;
    let k_orig = intent("005930", OrderSide::Buy, seq_pair.0);
    ledger.seed_accepted(&k_orig, "mkt:0007200", "10", "KRW", now)?;
    let ctx = AckCtx {
        rt,
        client,
        ledger: &ledger,
        clock,
        sc: &sc,
        pol: &pol,
        now,
    };
    let (k_cxl, c_out) = submit_kr_cancel(&ctx, seq_pair.1, k_orig, "mkt:0007200")?;
    assert!(matches!(
        c_out,
        NhCancelSubmitOutcome::Dispatched {
            outcome: NhCancelDispatchOutcome::Unknown { ref reason },
            ..
        } if reason == "nh_write_contradictory_error_message"
    ));
    assert!(matches!(
        ledger.record_for(&k_cxl).ok_or("missing")?.state,
        LedgerState::Unknown { .. }
    ));
    assert_eq!(ledger.unresolved_unknown_count(TEST_ACCOUNT_REF), 1);
    assert_account_frozen(&ctx, seq_pair.1 + 10)
}

#[test]
fn unaccepted_and_non_positive_ack_isolated_as_unknown_for_order_and_cancel() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(replies()?)?;
    let client = NhOrderClient::new(unlocked_nh_config(&srv.origin, false)?)?;
    let sc = nh_scope(Market::Kr, Mode::Demo);
    let pol = policy(Market::Kr, Mode::Demo, 1, "10000000")?;

    assert_order_isolated_unknown(
        &rt,
        &client,
        &clock,
        now,
        711,
        "nh_write_contradictory_error_message",
    )?;
    assert_cancel_isolated_unknown(&rt, &client, &clock, now, (721, 722))?;
    assert_cancel_isolated_unknown(&rt, &client, &clock, now, (723, 724))?;
    assert_order_isolated_unknown(
        &rt,
        &client,
        &clock,
        now,
        731,
        "nh_write_unconfirmed_success_message",
    )?;
    assert_order_isolated_unknown(
        &rt,
        &client,
        &clock,
        now,
        732,
        "nh_write_unconfirmed_success_message",
    )?;

    let ok_ledger = ledger_with_gen(1)?;
    let ctx_ok = AckCtx {
        rt: &rt,
        client: &client,
        ledger: &ok_ledger,
        clock: &clock,
        sc: &sc,
        pol: &pol,
        now,
    };
    let (k_ok, o_ok) = submit_kr_order(&ctx_ok, 741)?;
    assert!(matches!(
        o_ok,
        NhOrderSubmitOutcome::Dispatched {
            outcome: NhOrderDispatchOutcome::Accepted(ref rec),
            ..
        } if rec.order_id == "mkt:0007206"
    ));
    let (_, c_ok) = submit_kr_cancel(&ctx_ok, 742, k_ok, "mkt:0007206")?;
    assert!(matches!(
        c_ok,
        NhCancelSubmitOutcome::Dispatched {
            outcome: NhCancelDispatchOutcome::CancelPendingReconcile { ref cancel_order_id, .. },
            ..
        } if cancel_order_id == "mkt:0007207"
    ));
    assert_eq!(ok_ledger.unresolved_unknown_count(TEST_ACCOUNT_REF), 0);
    assert_eq!(srv.finish()?.len(), 7);
    Ok(())
}
