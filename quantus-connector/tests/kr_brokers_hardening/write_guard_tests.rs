//! Write-path regressions. Every order client here is locked to a loopback mock server.
use std::sync::atomic::{AtomicUsize, Ordering};

use qb_types::{
    time::{Clock, UtcInstant},
    Currency, Price, Qty,
};
use quantus_connector::{
    kb_cancel_fingerprint, kis_cancel_fingerprint, kis_order_fingerprint, ls_cancel_fingerprint,
    ls_order_fingerprint, meritz_modify_fingerprint, toss_order_fingerprint,
    KbCancelDispatchOutcome, KbCancelOrderRequest, KbCancelSubmitOutcome, KbOrderClient, KbUsVenue,
    KbWriteGuard, KisCancelRequest, KisOrderClient, KisOrderRequest, KisOrderType, KisWriteError,
    KisWriteGuard, LsCancelDispatchOutcome, LsCancelOrderRequest, LsCancelSubmitOutcome,
    LsNewOrderRequest, LsOrderClient, LsOrderType, LsUsVenue, LsWriteGuard, Market,
    MeritzModifyOrderRequest, MeritzOrderClient, MeritzOrderError, MeritzOrderType, MeritzUsVenue,
    MeritzWriteGuard, OrderSide, TossNewOrderRequest, TossOrderClient, TossOrderDispatchOutcome,
    TossOrderSubmitOutcome, TossWriteGuard,
};
use rust_decimal::Decimal;
use serde_json::{json, Value};
use time::ext::NumericalDuration;

use crate::{
    configs::{
        approval, clock, deadline, instant, intent, kb, kis, ledger, ls, meritz, policy, runtime,
        scope, toss, Kr, NOW_SECS, TODAY,
    },
    ls_kb_tests::{kb_us_order, kb_us_orders, ls_us_page},
    meritz_tests::meritz_page,
    server::{Loopback, Reply, TestResult},
};

#[test]
fn kis_refuses_an_order_that_differs_from_the_approved_intent() -> TestResult {
    let server = Loopback::start(Vec::new())?;
    let client = KisOrderClient::new(kis(&server.origin))?;
    let (rt, clk, book, sc) = (runtime()?, clock()?, ledger()?, scope(Kr::Kis, Market::Kr));
    let pol = policy(&sc)?;
    let request = KisOrderRequest {
        symbol: "000660".to_owned(),
        side: OrderSide::Sell,
        order_type: KisOrderType::Limit,
        quantity: Qty::parse("1")?,
        price: Some(Price::parse("70000", Currency::new("KRW")?)?),
        us_venue: None,
    };
    for (symbol, side, expected) in [
        ("005930", OrderSide::Sell, "kis_intent_symbol_mismatch"),
        ("000660", OrderSide::Buy, "kis_intent_side_mismatch"),
    ] {
        let key = intent(symbol, side, 1);
        let ok = approval(&key, kis_order_fingerprint(&sc, &key, &request, None)?)?;
        let guard = KisWriteGuard {
            policy: &pol,
            approval: &ok,
            intent_key: &key,
            scope: &sc,
            market_reference_price: None,
        };
        let refused = rt.block_on(client.place_order(&guard, &request, &book, &clk, deadline()?));
        let want = KisWriteError::InvalidConfig {
            reason: expected.to_owned(),
        };
        assert_eq!(refused.err(), Some(want));
        assert!(book.record_for(&key).is_none());
    }

    let cancel = KisCancelRequest {
        order_id: "42".to_owned(),
        symbol: "000660".to_owned(),
        quantity: Qty::parse("1")?,
        trade_date: Some(TODAY.to_owned()),
        us_venue: None,
    };
    let key = intent("005930", OrderSide::Buy, 2);
    let ok = approval(&key, kis_cancel_fingerprint(&sc, &key, &cancel)?)?;
    let guard = KisWriteGuard {
        policy: &pol,
        approval: &ok,
        intent_key: &key,
        scope: &sc,
        market_reference_price: None,
    };
    let refused = rt.block_on(client.cancel_order(&guard, &cancel, None, &book, &clk, deadline()?));
    let want = KisWriteError::InvalidConfig {
        reason: "kis_intent_symbol_mismatch".to_owned(),
    };
    assert_eq!(refused.err(), Some(want));
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn toss_order_ack_with_a_non_text_client_order_id_is_unknown() -> TestResult {
    let reply = Reply::json(&json!({"result": {"orderId": "o-1", "clientOrderId": 123}}));
    let server = Loopback::start(vec![reply])?;
    let client = TossOrderClient::new(toss(&server.origin).with_dry_run(false))?;
    let sc = scope(Kr::Toss, Market::Kr);
    let pol = policy(&sc)?;
    let key = intent("005930", OrderSide::Buy, 1);
    let request = TossNewOrderRequest::limit("005930", OrderSide::Buy, 1, Decimal::from(70_000));
    let ok = approval(&key, toss_order_fingerprint(&sc, &request)?)?;
    let guard = TossWriteGuard {
        policy: &pol,
        approval: &ok,
        intent_key: &key,
        scope: &sc,
    };
    let sent = runtime()?.block_on(client.submit_order(
        &guard,
        &request,
        &ledger()?,
        &clock()?,
        deadline()?,
    ))?;
    let TossOrderSubmitOutcome::Dispatched { outcome, .. } = sent else {
        return Err("expected a dispatched outcome".into());
    };
    let want = TossOrderDispatchOutcome::Unknown {
        reason: "toss_order_response_client_order_id_mismatch".to_owned(),
    };
    assert_eq!(outcome, want);
    assert_eq!(server.finish()?.len(), 1);
    Ok(())
}

#[test]
fn ls_us_cancel_stops_when_the_broker_row_is_for_the_opposite_side() -> TestResult {
    let ack = json!({"rsp_cd": "00000", "rsp_msg": "OK", "COSAT00301OutBlock2": {"OrdNo": "8901"}});
    let server = Loopback::start(vec![Reply::json(&ack), ls_us_page("01", [4, 0, 4])])?;
    let cfg = ls(&server.origin)
        .with_dry_run(false)
        .with_writes_verified(true);
    let client = LsOrderClient::new(cfg)?;
    let sc = scope(Kr::Ls, Market::Us);
    let (pol, book) = (policy(&sc)?, ledger()?);
    let original = intent("AAPL", OrderSide::Buy, 1);
    let (rt, clk) = (runtime()?, clock()?);
    let parent = LsNewOrderRequest {
        symbol: "AAPL".to_owned(),
        side: OrderSide::Buy,
        order_type: LsOrderType::Limit,
        quantity: Qty::parse("4")?,
        price: Some(Price::parse("190.50", Currency::new("USD")?)?),
        us_venue: Some(LsUsVenue::Nasdaq),
        ord_dt: Some(TODAY.to_owned()),
    };
    let ok = approval(
        &original,
        ls_order_fingerprint(&sc, &original, &parent, None)?,
    )?;
    let guard = LsWriteGuard {
        policy: &pol,
        approval: &ok,
        intent_key: &original,
        scope: &sc,
        market_reference_price: None,
    };
    rt.block_on(client.submit_order(&guard, &parent, &book, &clk, deadline()?))?;
    let key = intent("AAPL", OrderSide::Buy, 2);
    let request = LsCancelOrderRequest {
        order_id: "8901".to_owned(),
        symbol: "AAPL".to_owned(),
        quantity: Qty::parse("4")?,
        us_venue: Some(LsUsVenue::Nasdaq),
        ord_dt: Some(TODAY.to_owned()),
        original_intent_key: original,
    };
    let ok = approval(&key, ls_cancel_fingerprint(&sc, &key, &request)?)?;
    let guard = LsWriteGuard {
        policy: &pol,
        approval: &ok,
        intent_key: &key,
        scope: &sc,
        market_reference_price: None,
    };
    let sent = rt.block_on(client.cancel_order(&guard, &request, &book, &clk, deadline()?))?;
    let LsCancelSubmitOutcome::Dispatched { outcome, .. } = sent else {
        return Err("expected a dispatched outcome".into());
    };
    let want = LsCancelDispatchOutcome::NotSent {
        reason: "ls order rejected pre-send: ls_us_cancel_side_mismatch".to_owned(),
    };
    assert_eq!(outcome, want);
    // The parent order and the history lookup reached the broker; no cancel did.
    assert_eq!(server.finish()?.len(), 2);
    Ok(())
}

#[test]
fn kb_us_cancel_stops_when_the_broker_row_is_for_the_opposite_side() -> TestResult {
    let server = Loopback::start(vec![kb_us_orders(&[kb_us_order("01", ["4", "0", "4"])])])?;
    let client = KbOrderClient::new(kb(&server.origin).with_dry_run(false))?;
    let sc = scope(Kr::Kb, Market::Us);
    let (pol, book) = (policy(&sc)?, ledger()?);
    let original = intent("AAPL", OrderSide::Buy, 1);
    book.seed_accepted(&original, "0008901", "4", "USD", instant(NOW_SECS)?)?;
    let key = intent("AAPL", OrderSide::Buy, 2);
    let request = KbCancelOrderRequest {
        order_id: "0008901".to_owned(),
        symbol: "AAPL".to_owned(),
        quantity: Qty::parse("4")?,
        us_venue: Some(KbUsVenue::Nasdaq),
        original_intent_key: original,
    };
    let fingerprint = kb_cancel_fingerprint(&sc, &key, &request, Some(KbUsVenue::Nasdaq))?;
    let ok = approval(&key, fingerprint)?;
    let guard = KbWriteGuard {
        policy: &pol,
        approval: &ok,
        intent_key: &key,
        scope: &sc,
    };
    let sent = runtime()?.block_on(client.cancel_order(
        &guard,
        &request,
        &book,
        &clock()?,
        deadline()?,
    ))?;
    let KbCancelSubmitOutcome::Dispatched { outcome, .. } = sent else {
        return Err("expected a dispatched outcome".into());
    };
    let want = KbCancelDispatchOutcome::NotSent {
        reason: "kb_us_cancel_side_mismatch".to_owned(),
    };
    assert_eq!(outcome, want);
    assert_eq!(server.finish()?.len(), 1);
    Ok(())
}

/// Stays at `NOW_SECS` until the loopback server has answered, then jumps two minutes ahead.
struct JumpAfter {
    calls: AtomicUsize,
    steady: usize,
}

impl Clock for JumpAfter {
    fn now(&self) -> Result<UtcInstant, time::error::ComponentRange> {
        let start = time::OffsetDateTime::from_unix_timestamp(NOW_SECS)?;
        let late = self.calls.fetch_add(1, Ordering::Relaxed) >= self.steady;
        UtcInstant::from_offset(if late { start + 120.seconds() } else { start })
    }
}

fn meritz_open_order() -> Value {
    json!({
        "oder_date": TODAY, "oder_no": 3001, "orgl_oder_no": 0, "iscd": "AAPL.OQ",
        "seln_byov_clcd": "2", "oder_dqty": "3", "ovrs_stck_oder_prc": "190.00",
        "cntg_dqty": "0", "cntg_crnc_prc": "0", "ncnt_odqt": 3, "crcd": "USD",
        "ovrs_stck_oder_stat_cls_code": "0", "oder_rctf_cncl_cls_code": "0",
        "ovrs_stck_mrkt_tr_cls_code": "0537", "aspr_type_code": "2"
    })
}

#[test]
fn meritz_us_modify_is_not_sent_once_the_policy_has_expired() -> TestResult {
    // The policy lasts 60 seconds. Whichever clock read is the first late one, no modify may go out
    // unless every read, including the one at send time, was inside the policy.
    let mut saw_expiry_at_send = false;
    for steady in 1..8 {
        let ack = json!({
            "rsp_cd": "0001", "rsp_msg": "", "tr_cont": "0",
            "data": {"oder_no": 3002, "warn_cls_code": "0", "warn_msg": ""}
        });
        let replies = vec![meritz_page(&[meritz_open_order()]), Reply::json(&ack)];
        let server = Loopback::start(replies)?;
        let cfg = meritz(&server.origin)
            .with_spec_verified(true)
            .with_allow_live_orders(true)
            .with_dry_run(false);
        let client = MeritzOrderClient::new(cfg)?;
        let sc = scope(Kr::Meritz, Market::Us);
        let (pol, book) = (policy(&sc)?, ledger()?);
        let original = intent("AAPL", OrderSide::Buy, 1);
        book.seed_accepted(&original, "3001", "3", "USD", instant(NOW_SECS)?)?;
        let key = intent("AAPL", OrderSide::Buy, 2);
        let request = MeritzModifyOrderRequest {
            original_intent_key: original,
            original_order_id: "3001".to_owned(),
            symbol: "AAPL".to_owned(),
            side: OrderSide::Buy,
            order_type: MeritzOrderType::Limit,
            quantity: Qty::parse("2")?,
            price: Some(Price::parse("189.50", Currency::new("USD")?)?),
            order_date: Some(TODAY.to_owned()),
            us_venue: Some(MeritzUsVenue::Nasdaq),
        };
        let ok = approval(&key, meritz_modify_fingerprint(&sc, &key, &request)?)?;
        let guard = MeritzWriteGuard {
            policy: &pol,
            approval: &ok,
            intent_key: &key,
            scope: &sc,
        };
        let clk = JumpAfter {
            calls: AtomicUsize::new(0),
            steady,
        };
        let result =
            runtime()?.block_on(client.modify_order(&guard, &request, &book, &clk, deadline()?));
        let posts = server
            .finish()?
            .iter()
            .filter(|r| r.method == "POST")
            .count();
        if let Err(MeritzOrderError::PolicyRejected { reason }) = &result {
            assert_eq!(reason, "policy_expired");
            assert_eq!(posts, 0);
            assert!(book.record_for(&key).is_none());
            saw_expiry_at_send = true;
        } else {
            // Sent: the clock may only have jumped after the send-time check.
            assert!(result.is_ok() && posts == 1 && saw_expiry_at_send);
        }
    }
    assert!(saw_expiry_at_send);
    Ok(())
}
