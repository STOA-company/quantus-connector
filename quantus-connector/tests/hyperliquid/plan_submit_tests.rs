//! Planner output submitted leg by leg through the guarded order client.
use std::collections::BTreeMap;

use quantus_connector::{
    hl_plan_rebalance_orders, HlErrorKind, HlMarginMode, HlMarginModeEvidence, HlNewOrderRequest,
    HlPlannedOrder, OrderSide,
};
use rust_decimal::Decimal;
use serde_json::json;

use crate::{
    exposure_harness::{Rig, Snap},
    plan_tests::{input, sample_catalog, sample_plan, weights},
    support::{dec, now_instant, TestResult},
};

fn to_request(rig: &Rig, leg: &HlPlannedOrder, gross: Decimal) -> TestResult<HlNewOrderRequest> {
    let template = rig.btc(OrderSide::Buy, "1", Snap::flat("1"))?;
    let mut exposure = template.exposure;
    exposure.coin = leg.spec.coin.clone();
    exposure.equity_usd = leg.equity_usd;
    exposure.current_gross_notional_usd = gross;
    exposure.current_coin_position_sz = leg.current_coin_position_sz;
    let margin = HlMarginModeEvidence::new(
        leg.env,
        &exposure.trading_user_address,
        &leg.spec.coin,
        HlMarginMode::Isolated,
        1,
        now_instant()?,
    )?;
    let mut order = HlNewOrderRequest::from_planned(leg, exposure, Some(margin))?;
    order.attach_builder = false;
    Ok(order)
}

fn filled_reply(leg: &HlPlannedOrder, oid: usize) -> serde_json::Value {
    json!({ "status": "ok", "response": { "type": "order", "data": { "statuses": [{ "filled": {
        "totalSz": leg.size.normalize().to_string(),
        "avgPx": leg.limit_px.normalize().to_string(),
        "oid": oid
    } }] } } })
}

#[test]
fn sample_rebalance_executes_every_leg_on_one_snapshot_with_unique_nonces() -> TestResult {
    let plan = sample_plan()?;
    let replies = plan
        .orders
        .iter()
        .zip(700_000..)
        .map(|(leg, oid)| filled_reply(leg, oid))
        .collect();
    let rig = Rig::new("0xa500000000000000000000000000000000000001", replies)?;
    let client = rig.client()?;
    let gross = plan
        .orders
        .first()
        .ok_or("empty plan")?
        .pre_gross_notional_usd;
    for (leg, seq) in plan.orders.iter().zip(1..) {
        rig.expect_sent(&client, seq, &to_request(&rig, leg, gross)?, 0)?;
    }
    let seen = rig.finish()?;
    assert_eq!(seen.len(), 6);
    let nonces: Vec<_> = seen
        .iter()
        .filter_map(|r| r.body.pointer("/nonce")?.as_u64())
        .collect();
    assert_eq!(nonces.len(), 6);
    assert!(nonces.is_sorted_by(|a, b| a < b));
    Ok(())
}

#[test]
fn planned_sign_change_is_spent_once() -> TestResult {
    // Short 0.5x to long 0.5x: the planner emits one order through zero.
    let mut held = BTreeMap::new();
    held.insert("BTC".to_owned(), dec("-0.0105")?);
    let catalog = sample_catalog()?;
    let plan =
        hl_plan_rebalance_orders(&input(&catalog, "1000", held, weights(&[("BTC", "0.5")])?)?)?;
    let leg = plan.orders.first().ok_or("missing leg")?;
    assert!(!leg.reduce_only);
    assert!(leg.size > leg.current_coin_position_sz.abs());

    let rig = Rig::new(
        "0xa500000000000000000000000000000000000002",
        vec![filled_reply(leg, 1)],
    )?;
    let order = to_request(&rig, leg, leg.pre_gross_notional_usd)?;
    let client = rig.client()?;
    rig.expect_sent(&client, 1, &order, 0)?;
    rig.expect_refused(&client, 2, &order, 0)?;

    // A plan made for another position or coin cannot borrow this evidence.
    let mut moved = order.exposure.clone();
    moved.current_coin_position_sz = Decimal::ZERO;
    let mut other = order.exposure.clone();
    other.coin = "ETH".to_owned();
    for evidence in [moved, other] {
        assert_eq!(
            HlNewOrderRequest::from_planned(leg, evidence, order.margin_mode.clone())
                .err()
                .map(|e| e.kind),
            Some(HlErrorKind::InvalidOrderSpec)
        );
    }
    assert_eq!(rig.finish()?.len(), 1);
    Ok(())
}

#[test]
fn planner_values_shorts_conservatively_and_survives_extreme_decimals() -> TestResult {
    let catalog = sample_catalog()?;
    let mut short = input(
        &catalog,
        "1000",
        BTreeMap::new(),
        weights(&[("BTC", "-1")])?,
    )?;
    short.slippage_bps = Some(0);
    short.open_orders_notional_usd = dec("15")?;
    assert_eq!(
        hl_plan_rebalance_orders(&short).err().map(|e| e.kind),
        Some(HlErrorKind::LeverageLimitExceeded)
    );
    let mut tiny = input(&catalog, "1000", BTreeMap::new(), weights(&[("BTC", "1")])?)?;
    let quote = tiny.prices.get_mut("BTC").ok_or("missing quote")?;
    quote.bid = Decimal::new(1, 28);
    quote.ask = Decimal::new(1, 28);
    assert!(hl_plan_rebalance_orders(&tiny).is_err());
    Ok(())
}
