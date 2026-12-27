//! Core Invariant #3 (`"0008901"` leading-zero `vendor_id` + `PgFaithfulTestLedger` reconcile).
use qb_types::Observed;
use quantus_connector::{
    kb_order_fingerprint, Broker, BrokerConfig, KbNewOrderRequest, KbOrderClient,
    KbOrderDispatchOutcome, KbOrderSubmitOutcome, KbReconcileTarget, KbWriteGuard, LedgerState,
    Market, Mode, OrderSide, ReconcileStatus,
};

use crate::fixtures::{
    kr_list, us_list, DayOrders, KrDayOrder, KrOrderAck, KrSymbolLookup, UsDayOrder,
};
use crate::server::pg_ledger::PgFaithfulTestLedger;
use crate::server::{
    approval, clock_at, deadline, intent_key, kb_ok, policy, price, qty, runtime, scope,
    us_write_cfg, MockKbOrderServer, TestResult, TEST_ACCOUNT,
};

pub(crate) fn ssqm2341_single<'a>(
    order_no: &'a str,
    isin: &'a str,
    quantity: &'a str,
    filled: &'a str,
    remaining: &'a str,
) -> DayOrders<KrDayOrder<'a>> {
    kr_list(vec![KrDayOrder::parent(
        order_no, quantity, filled, remaining,
    )
    .with_isin(isin)])
}

#[test]
fn leading_zero_0008901_submit_to_reconcile_zero_pg_faithful_conflicts() -> TestResult {
    let (rt, dl) = (runtime()?, deadline()?);
    let ((clk0, t0), (clk1, _), (clk2, _), (clk3, _)) =
        (clock_at(0)?, clock_at(10)?, clock_at(20)?, clock_at(30)?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;

    let srv = MockKbOrderServer::start(vec![
        kb_ok(KrOrderAck::new("0008901", "0000000010")),
        kb_ok(ssqm2341_single("0008901", "KR7005930003", "10", "4", "6")),
        kb_ok(KrSymbolLookup::new("KR7005930003", "005930")),
        kb_ok(ssqm2341_single("8901", "005930", "10", "10", "0")),
        kb_ok(ssqm2341_single("0008901", "005930", "10", "3", "7")),
        kb_ok(ssqm2341_single("0008901", "005930", "10", "10", "0")),
    ])?;
    let client = KbOrderClient::new(us_write_cfg(&srv.origin, false))?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(us_write_cfg(&srv.origin, false)))?;
    let sc = scope(Market::Kr, Mode::Demo);
    let key = intent_key("005930", OrderSide::Buy, 1);
    let req =
        KbNewOrderRequest::limit("005930", OrderSide::Buy, qty("10")?, price("70000", "KRW")?);
    let pol = policy(Market::Kr, Mode::Demo, 1, t0)?;
    let appr = approval(&key, kb_order_fingerprint(&sc, &key, &req, None)?, 1, t0);
    let guard = KbWriteGuard {
        policy: &pol,
        approval: &appr,
        intent_key: &key,
        scope: &sc,
    };

    let placed = rt.block_on(client.submit_order(&guard, &req, &ledger, &clk0, dl))?;
    assert!(matches!(
        placed,
        KbOrderSubmitOutcome::Dispatched {
            outcome: KbOrderDispatchOutcome::Accepted(ref r),
            ..
        } if r.order_id == "0008901"
    ));
    assert!(matches!(
        ledger.record_for(&key).map(|r| r.state),
        Some(LedgerState::Accepted { ref vendor_id, .. }) if vendor_id == "0008901"
    ));

    let target = KbReconcileTarget {
        intent_key: key,
        order_id: "0008901".to_owned(),
        symbol: "005930".to_owned(),
    };
    let partial = rt.block_on(broker.kb_reconcile_order(&sc, &target, &ledger, &clk1, dl))?;
    assert!(matches!(
        partial,
        Observed::Known(ref s)
            if s.vendor_id == "0008901"
                && s.cumulative_filled == qty("4")?
                && s.open_remaining == qty("6")?
                && s.status == ReconcileStatus::Open
    ));
    assert_eq!(
        rt.block_on(broker.kb_reconcile_order(&sc, &target, &ledger, &clk2, dl))?,
        Observed::Unknown {
            reason: "kb_reconcile_order_not_found".to_owned()
        }
    );
    assert_eq!(
        rt.block_on(broker.kb_reconcile_order(&sc, &target, &ledger, &clk2, dl))?,
        Observed::Unknown {
            reason: "kb_reconcile_monotonicity_violation".to_owned()
        }
    );
    let closed = rt.block_on(broker.kb_reconcile_order(&sc, &target, &ledger, &clk3, dl))?;
    assert!(matches!(
        closed,
        Observed::Known(ref s)
            if s.vendor_id == "0008901"
                && s.cumulative_filled == qty("10")?
                && s.open_remaining == qty("0")?
                && s.status == ReconcileStatus::Closed
    ));
    assert_eq!(ledger.save_reconcile_calls(), 2);
    assert_eq!(srv.finish()?.len(), 6);
    Ok(())
}

#[test]
fn unverified_cancel_gap_stays_unknown_and_us_leading_zero_reconciles() -> TestResult {
    let (rt, dl) = (runtime()?, deadline()?);
    let ((_, t0), (clk1, _)) = (clock_at(0)?, clock_at(10)?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;
    let kr_key = intent_key("005930", OrderSide::Buy, 10);
    ledger.seed_accepted(&kr_key, "0008910", "3", "KRW", t0)?;
    let us_key = intent_key("AAPL", OrderSide::Buy, 11);
    ledger.seed_accepted(&us_key, "0008911", "2", "USD", t0)?;

    let srv = MockKbOrderServer::start(vec![
        kb_ok(ssqm2341_single("0008910", "005930", "3", "1", "0")),
        kb_ok(us_list(vec![UsDayOrder::parent(
            "0008911",
            "2.000000",
            "2.000000",
            "0.000000",
            "190.000000",
        )])),
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kb(us_write_cfg(&srv.origin, true)))?;

    let kr_target = KbReconcileTarget {
        intent_key: kr_key.clone(),
        order_id: "0008910".to_owned(),
        symbol: "005930".to_owned(),
    };
    assert_eq!(
        rt.block_on(broker.kb_reconcile_order(
            &scope(Market::Kr, Mode::Demo),
            &kr_target,
            &ledger,
            &clk1,
            dl,
        ))?,
        Observed::Unknown {
            reason: "kb_reconcile_order_status_unknown".to_owned()
        }
    );
    assert!(ledger
        .record_for(&kr_key)
        .and_then(|r| r.reconciled)
        .is_none());

    let us_target = KbReconcileTarget {
        intent_key: us_key,
        order_id: "0008911".to_owned(),
        symbol: "AAPL".to_owned(),
    };
    let us_closed = rt.block_on(broker.kb_reconcile_order(
        &scope(Market::Us, Mode::Demo),
        &us_target,
        &ledger,
        &clk1,
        dl,
    ))?;
    assert!(matches!(
        us_closed,
        Observed::Known(ref s) if s.vendor_id == "0008911" && s.status == ReconcileStatus::Closed
    ));
    assert_eq!(srv.finish()?.len(), 2);
    Ok(())
}
