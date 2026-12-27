use crate::wire_fixtures::{kr_ack, us_ack};
#[path = "../common/nh_order_schemas.rs"]
mod order_schemas;
#[path = "../common/pg_faithful_ledger.rs"]
mod pg_faithful_ledger;

mod ack_classify_tests;
mod cancel_invariant_tests;
mod cancel_ledger_tests;
mod cash_limit_matrix;
mod fault_tests;
mod fixtures;
mod invariant_tests;
mod kr_unknown_scope_tests;
mod reconcile_cancel_tests;
mod server;
mod trade_date_and_cancel_tests;
mod venue_ack_tests;
mod wire_fixtures;

use quantus_connector::{
    Market, Mode, NhKrVenue, NhNewOrderRequest, NhOrderClient, NhOrderDispatchOutcome,
    NhOrderError, NhOrderSubmitOutcome, OrderSide, OrderType,
};
use serde_json::json;

use crate::server::{
    deadline, fixed_clock, guard, intent, kr_limit_req, ledger_with_gen, nh_scope, order_approval,
    policy, runtime, unlocked_nh_config, us_limit_req, MockReply, OrderLoopbackServer, TestResult,
    TEST_ACCOUNT_NO, TEST_APP_KEY, TEST_TOKEN,
};

struct SubmitCtx<'a> {
    rt: &'a tokio::runtime::Runtime,
    client: &'a NhOrderClient,
    ledger: &'a pg_faithful_ledger::PgFaithfulTestLedger,
    clock: &'a qb_types::time::FixedClock,
    now: qb_types::time::UtcInstant,
}

fn submit_ok_id(
    ctx: &SubmitCtx<'_>,
    scope: &quantus_connector::Scope,
    pol: &quantus_connector::PolicySnapshot,
    key: &quantus_connector::IntentKey,
    req: &NhNewOrderRequest,
) -> Result<String, Box<dyn std::error::Error>> {
    let app = order_approval(scope, key, req, pol.generation, ctx.now)?;
    let out = ctx.rt.block_on(ctx.client.submit_order(
        &guard(pol, &app, key, scope),
        req,
        ctx.ledger,
        ctx.clock,
        deadline()?,
    ))?;
    match out {
        NhOrderSubmitOutcome::Dispatched {
            outcome: NhOrderDispatchOutcome::Accepted(rec),
            ..
        } => Ok(rec.order_id),
        other @ (NhOrderSubmitOutcome::Dispatched { .. }
        | NhOrderSubmitOutcome::AlreadyRecorded { .. }) => {
            Err(format!("expected Accepted, got {other:?}").into())
        }
    }
}

fn assert_kr_us_wire_captures(seen: &[crate::server::CapturedReq]) -> TestResult {
    assert_eq!(seen.len(), 4);
    let first = seen.first().ok_or("missing")?;
    assert_eq!(
        (first.method.as_str(), first.path.as_str()),
        ("POST", "/krstock/order/v1/cashBuy")
    );
    assert_eq!(first.header("x-client-id"), Some(TEST_APP_KEY));
    assert_eq!(
        seen.get(1).ok_or("missing")?.path,
        "/krstock/order/v1/cashSell"
    );
    assert_eq!(
        seen.get(2)
            .ok_or("missing")?
            .json_body()?
            .pointer("/Input_0/wtm_cur_knd_cd"),
        Some(&json!("1"))
    );
    assert!(seen
        .get(3)
        .ok_or("missing")?
        .json_body()?
        .pointer("/Input_0/wtm_cur_knd_cd")
        .is_none());
    Ok(())
}

fn wire_contract_replies() -> Result<Vec<MockReply>, serde_json::Error> {
    Ok(vec![
        kr_ack("0001001")?,
        kr_ack("0001002")?,
        us_ack("0002001")?,
        us_ack("0002002")?,
    ])
}

#[test]
fn nh_kr_and_us_buy_sell_wire_contract_on_pg_faithful_ledger() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(wire_contract_replies()?)?;
    let client = NhOrderClient::new(unlocked_nh_config(&srv.origin, true)?)?;
    let dbg = format!("{client:?}");
    assert!(!dbg.contains(TEST_TOKEN) && !dbg.contains(TEST_ACCOUNT_NO));

    let ledger = ledger_with_gen(1)?;
    let ctx = SubmitCtx {
        rt: &rt,
        client: &client,
        ledger: &ledger,
        clock: &clock,
        now,
    };
    let (kr_sc, us_sc) = (
        nh_scope(Market::Kr, Mode::Demo),
        nh_scope(Market::Us, Mode::Demo),
    );
    let (kr_pol, us_pol) = (
        policy(Market::Kr, Mode::Demo, 1, "10000000")?,
        policy(Market::Us, Mode::Demo, 1, "100000")?,
    );

    let r1 = kr_limit_req(OrderSide::Buy, "2", "72000", Some(NhKrVenue::Krx))?;
    assert_eq!(
        submit_ok_id(
            &ctx,
            &kr_sc,
            &kr_pol,
            &intent("005930", OrderSide::Buy, 1),
            &r1
        )?,
        "mkt:0001001"
    );
    let r2 = kr_limit_req(OrderSide::Sell, "1", "73000", Some(NhKrVenue::Krx))?;
    assert_eq!(
        submit_ok_id(
            &ctx,
            &kr_sc,
            &kr_pol,
            &intent("005930", OrderSide::Sell, 2),
            &r2
        )?,
        "mkt:0001002"
    );
    let r3 = us_limit_req("AAPL", OrderSide::Buy, "2", "185.50")?;
    assert_eq!(
        submit_ok_id(
            &ctx,
            &us_sc,
            &us_pol,
            &intent("AAPL", OrderSide::Buy, 3),
            &r3
        )?,
        "us:0002001"
    );
    let r4 = us_limit_req("AAPL", OrderSide::Sell, "1", "190.25")?;
    assert_eq!(
        submit_ok_id(
            &ctx,
            &us_sc,
            &us_pol,
            &intent("AAPL", OrderSide::Sell, 4),
            &r4
        )?,
        "us:0002002"
    );

    assert_kr_us_wire_captures(&srv.finish()?)
}

#[test]
fn nh_write_locks_market_and_unt_reject_zero_http_zero_claims() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(vec![])?;
    let ledger = ledger_with_gen(2)?;
    let (kr_sc, us_sc) = (
        nh_scope(Market::Kr, Mode::Demo),
        nh_scope(Market::Us, Mode::Demo),
    );
    let (kr_pol, us_pol) = (
        policy(Market::Kr, Mode::Demo, 2, "10000000")?,
        policy(Market::Us, Mode::Demo, 2, "100000")?,
    );
    let k1 = intent("005930", OrderSide::Buy, 1);
    let req = kr_limit_req(OrderSide::Buy, "2", "72000", None)?;
    let app = order_approval(&kr_sc, &k1, &req, 2, now)?;

    let dry = NhOrderClient::new(unlocked_nh_config(&srv.origin, false)?.with_dry_run(true))?;
    assert!(matches!(
        rt.block_on(dry.submit_order(
            &guard(&kr_pol, &app, &k1, &kr_sc),
            &req,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(NhOrderError::PolicyRejected { ref reason }) if reason == "nh_dry_run_active"
    ));

    let kr_only = NhOrderClient::new(unlocked_nh_config(&srv.origin, false)?)?;
    let us_req = us_limit_req("AAPL", OrderSide::Buy, "1", "185.00")?;
    let k_us = intent("AAPL", OrderSide::Buy, 2);
    let a_us = order_approval(&us_sc, &k_us, &us_req, 2, now)?;
    assert!(matches!(
        rt.block_on(kr_only.submit_order(
            &guard(&us_pol, &a_us, &k_us, &us_sc),
            &us_req,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(NhOrderError::PreSendRejected { .. })
    ));

    let mkt = NhNewOrderRequest {
        order_type: OrderType::Market,
        price: None,
        ..req.clone()
    };
    assert!(matches!(
        rt.block_on(kr_only.submit_order(
            &guard(&kr_pol, &app, &k1, &kr_sc),
            &mkt,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(NhOrderError::PreSendRejected { .. })
    ));

    let unt = kr_limit_req(OrderSide::Buy, "2", "72000", Some(NhKrVenue::Unt))?;
    assert!(matches!(
        rt.block_on(kr_only.submit_order(
            &guard(&kr_pol, &app, &k1, &kr_sc),
            &unt,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(NhOrderError::PreSendRejected { .. })
    ));
    assert_eq!((ledger.claim_calls(), srv.finish()?.len()), (0, 0));
    Ok(())
}

#[test]
fn nh_generation_fence_idempotency_and_payload_conflict() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let srv = OrderLoopbackServer::start(vec![kr_ack("0003001")?])?;
    let client = NhOrderClient::new(unlocked_nh_config(&srv.origin, false)?)?;
    let ledger = ledger_with_gen(2)?;
    let kr_sc = nh_scope(Market::Kr, Mode::Demo);
    let kr_pol = policy(Market::Kr, Mode::Demo, 2, "10000000")?;
    let k1 = intent("005930", OrderSide::Buy, 1);
    let req = kr_limit_req(OrderSide::Buy, "2", "72000", None)?;
    let app = order_approval(&kr_sc, &k1, &req, 2, now)?;

    let stale_pol = policy(Market::Kr, Mode::Demo, 1, "10000000")?;
    let stale_app = order_approval(&kr_sc, &k1, &req, 1, now)?;
    assert!(matches!(
        rt.block_on(client.submit_order(&guard(&stale_pol, &stale_app, &k1, &kr_sc), &req, &ledger, &clock, deadline()?)),
        Err(NhOrderError::PolicyRejected { ref reason }) if reason.contains("generation_mismatch")
    ));

    assert!(matches!(
        rt.block_on(client.submit_order(
            &guard(&kr_pol, &app, &k1, &kr_sc),
            &req,
            &ledger,
            &clock,
            deadline()?
        ))?,
        NhOrderSubmitOutcome::Dispatched {
            outcome: NhOrderDispatchOutcome::Accepted(_),
            ..
        }
    ));
    assert!(matches!(
        rt.block_on(client.submit_order(
            &guard(&kr_pol, &app, &k1, &kr_sc),
            &req,
            &ledger,
            &clock,
            deadline()?
        ))?,
        NhOrderSubmitOutcome::AlreadyRecorded { .. }
    ));

    let diff_req = kr_limit_req(OrderSide::Buy, "3", "72000", None)?;
    let diff_app = order_approval(&kr_sc, &k1, &diff_req, 2, now)?;
    assert!(matches!(
        rt.block_on(client.submit_order(
            &guard(&kr_pol, &diff_app, &k1, &kr_sc),
            &diff_req,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(NhOrderError::Conflict(_))
    ));
    assert_eq!(srv.finish()?.len(), 1);
    Ok(())
}
