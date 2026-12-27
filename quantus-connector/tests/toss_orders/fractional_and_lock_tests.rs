use qb_types::time::FixedClock;
use quantus_connector::{
    Market, Mode, OrderSide, TossNewOrderRequest, TossOrderDispatchOutcome, TossOrderError,
    TossOrderSubmitOutcome, TossTimeInForce,
};
use rust_decimal::Decimal;
use serde_json::Value;
use time::Month;

use crate::{
    ledger::{build_client, in_session_clock, policy, scope, utc, TestLedger, TestResult},
    order_tests::submit_order_once,
    server::{json_ok, MockTossOrderServer},
};

#[test]
fn us_pilot_fractional_dry_run_and_live_locks_block_before_http_and_claim() -> TestResult {
    let server = MockTossOrderServer::start(vec![])?;
    let ledger = TestLedger::new();
    let clock = in_session_clock()?;
    let us_sc = scope(Market::Us, Mode::Demo);
    let us_pol = policy(&us_sc, "500", "USD", 1, clock.0)?;

    let lim = TossNewOrderRequest::limit("AAPL", OrderSide::Buy, 1, Decimal::from(190));
    let no_pilot = build_client(&server.origin, false, false, false)?;
    assert!(matches!(
        submit_order_once(&no_pilot, &ledger, &us_sc, &us_pol, &clock, &lim, 1)?,
        Err(TossOrderError::PreSendRejected { ref reason }) if reason == "toss_us_pilot_disabled"
    ));

    let pilot_only = build_client(&server.origin, true, false, false)?;
    let amt = TossNewOrderRequest::amount_market_buy("AAPL", Decimal::from_str_exact("57.12")?);
    assert!(matches!(
        submit_order_once(&pilot_only, &ledger, &us_sc, &us_pol, &clock, &amt, 2)?,
        Err(TossOrderError::PreSendRejected { ref reason }) if reason == "toss_us_fractional_disabled"
    ));
    let frac =
        TossNewOrderRequest::fractional_market_sell("AAPL", Decimal::from_str_exact("0.300001")?)
            .with_market_reference_price(Decimal::from(190));
    assert!(matches!(
        submit_order_once(&pilot_only, &ledger, &us_sc, &us_pol, &clock, &frac, 3)?,
        Err(TossOrderError::PreSendRejected { ref reason }) if reason == "toss_us_fractional_disabled"
    ));

    let dry_client = build_client(&server.origin, true, true, true)?;
    assert!(matches!(
        submit_order_once(&dry_client, &ledger, &us_sc, &us_pol, &clock, &lim, 4)?,
        Err(TossOrderError::PolicyRejected { ref reason }) if reason == "toss_dry_run_active"
    ));
    let live_sc = scope(Market::Us, Mode::Live);
    let live_pol = policy(&live_sc, "500", "USD", 1, clock.0)?;
    let full = build_client(&server.origin, true, true, false)?;
    assert!(matches!(
        submit_order_once(&full, &ledger, &live_sc, &live_pol, &clock, &lim, 5)?,
        Err(TossOrderError::PolicyRejected { ref reason }) if reason == "toss_live_mode_forbidden"
    ));

    assert_eq!(ledger.claim_calls(), 0);
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn us_whole_market_and_kr_us_close_orders_rejected_pre_send() -> TestResult {
    let server = MockTossOrderServer::start(vec![])?;
    let full = build_client(&server.origin, true, true, false)?;
    let ledger = TestLedger::new();
    let clock = in_session_clock()?;

    let us_sc = scope(Market::Us, Mode::Demo);
    let us_pol = policy(&us_sc, "500", "USD", 1, clock.0)?;
    let us_mkt = TossNewOrderRequest::market("AAPL", OrderSide::Buy, 1)
        .with_market_reference_price(Decimal::from(190));
    assert!(matches!(
        submit_order_once(&full, &ledger, &us_sc, &us_pol, &clock, &us_mkt, 1)?,
        Err(TossOrderError::PreSendRejected { ref reason }) if reason == "toss_us_pilot_limit_only"
    ));
    let us_cls = TossNewOrderRequest::close("AAPL", OrderSide::Sell, 1, Decimal::from(190));
    assert!(matches!(
        submit_order_once(&full, &ledger, &us_sc, &us_pol, &clock, &us_cls, 2)?,
        Err(TossOrderError::PreSendRejected { ref reason }) if reason == "toss_close_order_unsupported"
    ));
    let whole_frac = TossNewOrderRequest::fractional_market_sell("AAPL", Decimal::from(3))
        .with_market_reference_price(Decimal::from(190));
    assert!(matches!(
        submit_order_once(&full, &ledger, &us_sc, &us_pol, &clock, &whole_frac, 3)?,
        Err(TossOrderError::PreSendRejected { ref reason }) if reason == "toss_fractional_sell_requires_fractional_qty"
    ));

    let kr_sc = scope(Market::Kr, Mode::Demo);
    let kr_pol = policy(&kr_sc, "500000", "KRW", 1, clock.0)?;
    let kr_cls = TossNewOrderRequest::limit("005930", OrderSide::Sell, 1, Decimal::from(70_000))
        .with_time_in_force(TossTimeInForce::Cls);
    assert!(matches!(
        submit_order_once(&full, &ledger, &kr_sc, &kr_pol, &clock, &kr_cls, 4)?,
        Err(TossOrderError::PreSendRejected { ref reason }) if reason == "toss_close_order_unsupported"
    ));

    assert_eq!(ledger.claim_calls(), 0);
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn us_fractional_outside_session_scale_and_notional_refused_pre_send() -> TestResult {
    let server = MockTossOrderServer::start(vec![])?;
    let client = build_client(&server.origin, true, true, false)?;
    let ledger = TestLedger::new();
    let us_sc = scope(Market::Us, Mode::Demo);

    let amt_req = TossNewOrderRequest::amount_market_buy("AAPL", Decimal::from_str_exact("57.12")?);
    for ts in [
        utc(2026, Month::October, 16, 13, 29, 59)?,
        utc(2026, Month::October, 16, 19, 0, 0)?,
        utc(2026, Month::October, 17, 15, 0, 0)?,
        utc(2026, Month::November, 2, 13, 30, 0)?,
    ] {
        let pol = policy(&us_sc, "500", "USD", 1, ts)?;
        assert!(matches!(
            submit_order_once(&client, &ledger, &us_sc, &pol, &FixedClock(ts), &amt_req, 1)?,
            Err(TossOrderError::PreSendRejected { ref reason }) if reason == "toss_fractional_outside_session"
        ));
    }

    let clock = in_session_clock()?;
    let pol = policy(&us_sc, "100", "USD", 1, clock.0)?;
    let bad_amt =
        TossNewOrderRequest::amount_market_buy("AAPL", Decimal::from_str_exact("57.123")?);
    assert!(matches!(
        submit_order_once(&client, &ledger, &us_sc, &pol, &clock, &bad_amt, 2)?,
        Err(TossOrderError::PreSendRejected { ref reason }) if reason == "toss_amount_scale_exceeded"
    ));
    let bad_scale =
        TossNewOrderRequest::fractional_market_sell("AAPL", Decimal::from_str_exact("0.1234567")?)
            .with_market_reference_price(Decimal::from(190));
    assert!(matches!(
        submit_order_once(&client, &ledger, &us_sc, &pol, &clock, &bad_scale, 3)?,
        Err(TossOrderError::PreSendRejected { ref reason }) if reason == "toss_fractional_qty_scale_exceeded"
    ));
    let over_cap =
        TossNewOrderRequest::fractional_market_sell("AAPL", Decimal::from_str_exact("0.6")?)
            .with_market_reference_price(Decimal::from(200));
    assert!(matches!(
        submit_order_once(&client, &ledger, &us_sc, &pol, &clock, &over_cap, 4)?,
        Err(TossOrderError::PolicyRejected { ref reason }) if reason == "policy_notional_limit_exceeded"
    ));

    assert_eq!(ledger.claim_calls(), 0);
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn us_fractional_amount_buy_and_decimal_sell_emit_exact_vendor_wire_shapes() -> TestResult {
    let server = MockTossOrderServer::start(vec![
        json_ok(r#"{"result":{"orderId":"amt-buy-1"}}"#),
        json_ok(r#"{"result":{"orderId":"frac-sell-1"}}"#),
    ])?;
    let client = build_client(&server.origin, true, true, false)?;
    let ledger = TestLedger::new();
    let clock = in_session_clock()?;
    let us_sc = scope(Market::Us, Mode::Demo);
    let pol = policy(&us_sc, "100", "USD", 1, clock.0)?;

    let buy_req = TossNewOrderRequest::amount_market_buy("AAPL", Decimal::from_str_exact("57.12")?);
    let buy = submit_order_once(&client, &ledger, &us_sc, &pol, &clock, &buy_req, 1)??;
    assert!(matches!(
        buy,
        TossOrderSubmitOutcome::Dispatched {
            outcome: TossOrderDispatchOutcome::Accepted { ref order_id, .. },
            ..
        } if order_id == "amt-buy-1"
    ));

    let sell_req =
        TossNewOrderRequest::fractional_market_sell("AAPL", Decimal::from_str_exact("0.300001")?)
            .with_market_reference_price(Decimal::from(190));
    let sell = submit_order_once(&client, &ledger, &us_sc, &pol, &clock, &sell_req, 2)??;
    assert!(matches!(
        sell,
        TossOrderSubmitOutcome::Dispatched {
            outcome: TossOrderDispatchOutcome::Accepted { ref order_id, .. },
            ..
        } if order_id == "frac-sell-1"
    ));

    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 2);
    let buy_json: Value = serde_json::from_slice(&reqs.first().ok_or("missing buy")?.raw_body)?;
    assert_eq!(
        buy_json.get("orderAmount").and_then(Value::as_str),
        Some("57.12")
    );
    assert_eq!(
        buy_json.get("orderType").and_then(Value::as_str),
        Some("MARKET")
    );
    assert_eq!(buy_json.get("side").and_then(Value::as_str), Some("BUY"));
    assert!(buy_json.get("quantity").is_none());
    assert!(buy_json.get("price").is_none());
    assert!(buy_json.get("timeInForce").is_none());

    let sell_json: Value = serde_json::from_slice(&reqs.get(1).ok_or("missing sell")?.raw_body)?;
    assert_eq!(
        sell_json.get("quantity").and_then(Value::as_str),
        Some("0.300001")
    );
    assert_eq!(sell_json.get("side").and_then(Value::as_str), Some("SELL"));
    assert_eq!(
        sell_json.get("timeInForce").and_then(Value::as_str),
        Some("DAY")
    );
    assert!(sell_json.get("orderAmount").is_none());
    assert!(sell_json.get("price").is_none());
    assert!(sell_json.get("market_reference_price").is_none());
    Ok(())
}
