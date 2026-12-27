use std::collections::BTreeMap;

use qb_types::{Currency, Qty};
use quantus_connector::{
    BinanceAlgoDispatchOutcome, BinanceAlgoExitKind, BinanceAlgoSubmitOutcome,
    BinanceAttachedExitRequest, BinanceCancelAlgoOrderRequest, BinanceCancelAlgoOutcome,
    BinanceCancelAlgoSubmitOutcome, BinanceOrderError, BinanceWriteGuard, IntentKey, LedgerRecord,
    LedgerState, Mode, OrderSide, PayloadFingerprint, Product, ReconcileSnapshot, ReconcileStatus,
};
use rust_decimal::Decimal;

use crate::{
    ledger::{
        build_client, cancel_algo_approval, deadline, exit_approval, fixed_clock, instant, intent,
        policy, runtime, scope, TestLedger, TestResult,
    },
    server::{json_ok, MockBinanceOrderServer},
};

pub(crate) fn seed_accepted(
    ledger: &TestLedger,
    key: &IntentKey,
    cid: &str,
    vendor_id: &str,
    qty: &str,
    closed: bool,
) -> TestResult {
    let ts = instant(1_763_769_600)?;
    let q = Qty::parse(qty)?;
    let reconciled = if closed {
        Some(ReconcileSnapshot {
            account_id: key.account_id.clone(),
            client_order_id: cid.to_owned(),
            vendor_id: vendor_id.to_owned(),
            accepted_qty: q.clone(),
            cumulative_filled: q.clone(),
            confirmed_cancelled: Qty::parse("0")?,
            open_remaining: Qty::parse("0")?,
            fills: BTreeMap::new(),
            cancels: BTreeMap::new(),
            status: ReconcileStatus::Closed,
            pages_fetched: 2,
            last_observed_at: ts,
        })
    } else {
        None
    };
    ledger.insert_record(LedgerRecord {
        intent_key: key.clone(),
        fingerprint: PayloadFingerprint::parse_hex("b".repeat(64))?,
        client_order_id: cid.to_owned(),
        requested_qty: q.clone(),
        order_currency: Currency::new("USDT")?,
        generation: 1,
        attempt_id: 1,
        state: LedgerState::Accepted {
            vendor_id: vendor_id.to_owned(),
            accepted_qty: q,
            observed_at: ts,
        },
        reconciled,
    });
    Ok(())
}

#[test]
fn binance_attached_exit_rejects_spot_and_qty_over_parent_with_zero_claims() -> TestResult {
    let clk = fixed_clock()?;
    let srv = MockBinanceOrderServer::start(Vec::new())?;
    let client = build_client(Some(&srv.origin), Some(&srv.origin), false)?;
    let ledger = TestLedger::new();
    let rt = runtime()?;
    let lin_sc = scope(Product::Linear, Mode::Paper);
    let parent_key = intent(&lin_sc.account_ref, "BTC/USDT:USDT", OrderSide::Buy, 1);
    seed_accepted(&ledger, &parent_key, "parent-cid-1", "8100", "1.0", false)?;

    // Spot rejected with 0 claim & 0 HTTP
    let spot_sc = scope(Product::Spot, Mode::Paper);
    let spot_pol = policy(&spot_sc, "200000", 1)?;
    let spot_key = intent(&spot_sc.account_ref, "BTC/USDT", OrderSide::Sell, 2);
    let spot_req = BinanceAttachedExitRequest::new(
        parent_key.clone(),
        "parent-cid-1",
        "BTC/USDT",
        BinanceAlgoExitKind::StopMarket,
        Decimal::from_str_exact("0.5")?,
        Decimal::from_str_exact("85000")?,
    );
    let spot_app = exit_approval(&spot_sc, &spot_key, &spot_req, 1)?;
    let spot_guard = BinanceWriteGuard {
        policy: &spot_pol,
        approval: &spot_app,
        intent_key: &spot_key,
        scope: &spot_sc,
    };
    assert!(matches!(
        rt.block_on(client.submit_attached_exit(
            &spot_guard,
            &spot_req,
            &ledger,
            &clk,
            deadline()?
        )),
        Err(BinanceOrderError::PreSendRejected { .. })
    ));

    // Exit qty > parent qty rejected with 0 claim & 0 HTTP
    let lin_pol = policy(&lin_sc, "200000", 1)?;
    let over_key = intent(&lin_sc.account_ref, "BTC/USDT:USDT", OrderSide::Sell, 9);
    let over_req = BinanceAttachedExitRequest::new(
        parent_key,
        "parent-cid-1",
        "BTC/USDT:USDT",
        BinanceAlgoExitKind::StopMarket,
        Decimal::from_str_exact("1.5")?,
        Decimal::from_str_exact("85000")?,
    );
    let over_app = exit_approval(&lin_sc, &over_key, &over_req, 1)?;
    let over_guard = BinanceWriteGuard {
        policy: &lin_pol,
        approval: &over_app,
        intent_key: &over_key,
        scope: &lin_sc,
    };
    assert!(matches!(
        rt.block_on(client.submit_attached_exit(&over_guard, &over_req, &ledger, &clk, deadline()?)),
        Err(BinanceOrderError::PreSendRejected { ref reason }) if reason == "binance_attached_exit_qty_exceeds_parent"
    ));
    assert_eq!(ledger.claim_calls(), 0);
    assert!(srv.finish()?.is_empty());
    Ok(())
}

#[test]
fn binance_linear_attached_sl_tp_and_cancel_algo_preserve_parent_and_reduce_only() -> TestResult {
    let clk = fixed_clock()?;
    let srv = MockBinanceOrderServer::start(vec![
        json_ok(r#"{"algoId":9101,"algoStatus":"NEW"}"#),
        json_ok(r#"{"algoId":9102,"algoStatus":"NEW"}"#),
        json_ok(r#"{"algoId":9101,"code":"200","msg":"success"}"#),
    ])?;
    let client = build_client(None, Some(&srv.origin), false)?;
    let ledger = TestLedger::new();
    let rt = runtime()?;
    let sc = scope(Product::Linear, Mode::Paper);
    let pol = policy(&sc, "200000", 1)?;
    let parent_key = intent(&sc.account_ref, "BTC/USDT:USDT", OrderSide::Buy, 1);
    seed_accepted(&ledger, &parent_key, "parent-cid-1", "8100", "1.0", false)?;

    let ctx = ExitCtx {
        rt: &rt,
        client: &client,
        pol: &pol,
        sc: &sc,
        ledger: &ledger,
        clk: &clk,
    };
    let sl_key = intent(&sc.account_ref, "BTC/USDT:USDT", OrderSide::Sell, 2);
    let sl_req = BinanceAttachedExitRequest::new(
        parent_key.clone(),
        "parent-cid-1",
        "BTC/USDT:USDT",
        BinanceAlgoExitKind::StopMarket,
        Decimal::from_str_exact("0.6")?,
        Decimal::from_str_exact("85000")?,
    )
    .with_parent_order_id("8100");
    let (sl_cid, sl_id) = submit_accepted_exit(&ctx, &sl_key, &sl_req)?;
    assert_eq!(sl_id, "9101");
    assert!(sl_cid.starts_with("qsl"));

    let tp_key = intent(&sc.account_ref, "BTC/USDT:USDT", OrderSide::Sell, 3);
    let tp_req = BinanceAttachedExitRequest::new(
        parent_key,
        "parent-cid-1",
        "BTC/USDT:USDT",
        BinanceAlgoExitKind::TakeProfitMarket,
        Decimal::from_str_exact("0.6")?,
        Decimal::from_str_exact("98000")?,
    );
    let (tp_cid, tp_id) = submit_accepted_exit(&ctx, &tp_key, &tp_req)?;
    assert_eq!(tp_id, "9102");
    assert!(tp_cid.starts_with("qtp"));
    assert_ne!(sl_cid, tp_cid);

    let cncl_key = intent(&sc.account_ref, "BTC/USDT:USDT", OrderSide::Sell, 4);
    let cncl_req = BinanceCancelAlgoOrderRequest::new(sl_key, "BTC/USDT:USDT", "9101")
        .with_client_algo_id(sl_cid);
    assert_cancel_algo_pending(&ctx, &cncl_key, &cncl_req, "9101")?;

    let reqs = srv.finish()?;
    let sl_wire = reqs.first().ok_or("missing sl wire")?;
    assert_eq!(sl_wire.path, "/fapi/v1/algoOrder");
    assert_eq!(sl_wire.param("algoType"), Some("CONDITIONAL"));
    assert_eq!(sl_wire.param("type"), Some("STOP_MARKET"));
    assert_eq!(sl_wire.param("reduceOnly"), Some("true"));
    assert_eq!(sl_wire.param("closePosition"), None);
    let del_wire = reqs.get(2).ok_or("missing del wire")?;
    assert_eq!(del_wire.method, "DELETE");
    assert_eq!(del_wire.param("algoId"), Some("9101"));
    Ok(())
}

fn assert_cancel_algo_pending(
    ctx: &ExitCtx<'_>,
    key: &quantus_connector::IntentKey,
    req: &BinanceCancelAlgoOrderRequest,
    expected_id: &str,
) -> TestResult {
    let app = cancel_algo_approval(ctx.sc, key, req, 1)?;
    let guard = BinanceWriteGuard {
        policy: ctx.pol,
        approval: &app,
        intent_key: key,
        scope: ctx.sc,
    };
    let out = ctx.rt.block_on(ctx.client.cancel_algo_order(
        &guard,
        req,
        ctx.ledger,
        ctx.clk,
        deadline()?,
    ))?;
    assert!(matches!(
        out,
        BinanceCancelAlgoSubmitOutcome::Dispatched {
            outcome: BinanceCancelAlgoOutcome::CancelPendingReconcile { ref algo_id, .. },
            ..
        } if algo_id == expected_id
    ));
    assert!(matches!(
        ctx.ledger.snapshot(key).map(|r| r.state),
        Some(LedgerState::Unknown { .. })
    ));
    Ok(())
}

struct ExitCtx<'a> {
    rt: &'a tokio::runtime::Runtime,
    client: &'a quantus_connector::BinanceOrderClient,
    pol: &'a quantus_connector::PolicySnapshot,
    sc: &'a quantus_connector::Scope,
    ledger: &'a TestLedger,
    clk: &'a qb_types::time::FixedClock,
}

fn submit_accepted_exit(
    ctx: &ExitCtx<'_>,
    key: &quantus_connector::IntentKey,
    req: &BinanceAttachedExitRequest,
) -> Result<(String, String), Box<dyn std::error::Error>> {
    let app = exit_approval(ctx.sc, key, req, 1)?;
    let guard = BinanceWriteGuard {
        policy: ctx.pol,
        approval: &app,
        intent_key: key,
        scope: ctx.sc,
    };
    let BinanceAlgoSubmitOutcome::Dispatched {
        client_algo_id,
        outcome: BinanceAlgoDispatchOutcome::Accepted { algo_id, .. },
        ..
    } = ctx.rt.block_on(ctx.client.submit_attached_exit(
        &guard,
        req,
        ctx.ledger,
        ctx.clk,
        deadline()?,
    ))?
    else {
        return Err("expected accepted algo exit".into());
    };
    Ok((client_algo_id, algo_id))
}
