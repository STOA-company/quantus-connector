//! One offsetting position must never pay for two reversals.
use std::sync::Barrier;

use quantus_connector::{HlErrorKind, OrderSide};
use serde_json::json;

use crate::{
    exposure_harness::{fill, filled, resting, status, Rig, Snap},
    support::TestResult,
};

/// 1,000 USDC equity, 0.01 BTC short (or long) at 50,000.
const SHORT: Snap = Snap::holding("1000", "500", "-0.01");
const LONG: Snap = Snap::holding("1000", "500", "0.01");

#[test]
fn second_reversal_on_one_snapshot_is_refused_in_both_directions() -> TestResult {
    for (wallet, side, snap) in [
        (
            "0xa100000000000000000000000000000000000001",
            OrderSide::Buy,
            SHORT,
        ),
        (
            "0xa100000000000000000000000000000000000002",
            OrderSide::Sell,
            LONG,
        ),
    ] {
        let rig = Rig::new(wallet, vec![filled(1, "0.02")])?;
        // Independent clients of the wallet share the default tracker.
        let (first, second) = (rig.client()?, rig.client()?);
        let order = rig.btc(side, "0.02", snap)?;
        rig.expect_sent(&first, 1, &order, 0)?;
        rig.expect_refused(&second, 2, &order, 0)?;
        assert_eq!(rig.finish()?.len(), 1);
    }
    Ok(())
}

#[test]
fn concurrent_reversals_let_exactly_one_through() -> TestResult {
    for (wallet, side, snap) in [
        (
            "0xa100000000000000000000000000000000000003",
            OrderSide::Buy,
            SHORT,
        ),
        (
            "0xa100000000000000000000000000000000000004",
            OrderSide::Sell,
            LONG,
        ),
    ] {
        let rig = Rig::new(wallet, vec![filled(1, "0.02"), filled(2, "0.02")])?;
        let (first, second) = (rig.client()?, rig.client()?);
        let order = rig.btc(side, "0.02", snap)?;
        let barrier = Barrier::new(2);
        let run = |client, leg| {
            barrier.wait();
            rig.submit(client, leg, &order, 0)
                .map_err(|e| e.to_string())
        };
        let (a, b) = std::thread::scope(|s| {
            let one = s.spawn(|| run(&first, 1));
            let two = s.spawn(|| run(&second, 2));
            (one.join(), two.join())
        });
        let a = a.map_err(|_| "first thread panicked")??;
        let b = b.map_err(|_| "second thread panicked")??;
        assert!(a.is_ok() ^ b.is_ok(), "{a:?} / {b:?}");
        assert_eq!(
            a.err().or(b.err()).map(|e| e.kind),
            Some(HlErrorKind::LeverageLimitExceeded)
        );
        assert_eq!(rig.finish()?.len(), 1);
    }
    Ok(())
}

#[test]
fn partly_filled_reversal_keeps_counting_until_reconciled_and_visible() -> TestResult {
    let rig = Rig::new(
        "0xa100000000000000000000000000000000000005",
        vec![
            filled(1, "0.01"),
            status(1, OrderSide::Buy, 1, ("0.02", "0.01"), "canceled")?,
            json!([fill(OrderSide::Buy, 1, 11, "0.01", 0)]),
            filled(2, "0.02"),
        ],
    )?;
    let client = rig.client()?;
    let first = rig.btc(OrderSide::Buy, "0.02", SHORT)?;
    rig.expect_sent(&client, 1, &first, 0)?;

    rig.expect_refused(&client, 2, &rig.btc(OrderSide::Buy, "0.02", SHORT)?, 0)?;
    // The fresh snapshot shows the fill (short closed), but the other 0.01 may still be working.
    let fresh = rig.btc(OrderSide::Buy, "0.02", Snap::flat("1000").at(5))?;
    rig.expect_refused(&client, 2, &fresh, 5)?;

    rig.reconcile(1, &first, 6)?;
    // Cancelled rest released, fill visible in a snapshot taken after it: exactly 1x is available.
    let fresh = rig.btc(OrderSide::Buy, "0.02", Snap::flat("1000").at(7))?;
    rig.expect_sent(&client, 2, &fresh, 7)?;
    assert_eq!(rig.finish()?.len(), 4);
    Ok(())
}

#[test]
fn resting_reversal_blocks_the_next_one_even_when_a_newer_snapshot_omits_it() -> TestResult {
    let rig = Rig::new(
        "0xa100000000000000000000000000000000000006",
        vec![resting(1)],
    )?;
    let client = rig.client()?;
    rig.expect_sent(&client, 1, &rig.btc(OrderSide::Buy, "0.02", SHORT)?, 0)?;
    rig.expect_refused(&client, 2, &rig.btc(OrderSide::Buy, "0.02", SHORT)?, 0)?;
    // `open_orders = 0` although leg 1 still rests: the tracker does not rely on it.
    let newer = rig.btc(OrderSide::Buy, "0.02", SHORT.at(10))?;
    rig.expect_refused(&client, 2, &newer, 10)?;
    // The opposite side would only deepen the short to 0.02 while 0.02 bought at most flips it.
    rig.expect_refused(&client, 3, &rig.btc(OrderSide::Sell, "0.011", SHORT)?, 0)?;
    assert_eq!(rig.finish()?.len(), 1);
    Ok(())
}

#[test]
fn exits_stay_open_above_the_cap_except_when_they_enlarge_a_pending_reversal() -> TestResult {
    // Equity fell: the 0.01 short is 1.25x gross. Closing must work, opening must not.
    let over = Snap::holding("400", "500", "-0.01");
    let rig = Rig::new(
        "0xa100000000000000000000000000000000000007",
        vec![filled(1, "0.01")],
    )?;
    let client = rig.client()?;
    rig.expect_refused(&client, 1, &rig.btc(OrderSide::Buy, "0.02", over)?, 0)?;
    let mut close = rig.btc(OrderSide::Buy, "0.01", over)?;
    close.reduce_only = true;
    close.margin_mode = None;
    rig.expect_sent(&client, 2, &close, 0)?;
    // A second full close of the same short cannot flip the position, so it needs no budget.
    assert_eq!(rig.finish()?.len(), 1);

    // With a 0.02 reversal resting, closing the short first would let the reversal open 0.02 long.
    let snap = Snap::holding("600", "500", "-0.01");
    let rig = Rig::new(
        "0xa100000000000000000000000000000000000008",
        vec![resting(1)],
    )?;
    let client = rig.client()?;
    rig.expect_sent(&client, 1, &rig.btc(OrderSide::Buy, "0.02", snap)?, 0)?;
    let mut close = rig.btc(OrderSide::Buy, "0.01", snap)?;
    close.reduce_only = true;
    rig.expect_refused(&client, 2, &close, 0)?;
    assert_eq!(rig.finish()?.len(), 1);
    Ok(())
}

#[test]
fn orders_in_several_coins_share_one_snapshot_budget() -> TestResult {
    let rig = Rig::new(
        "0xa100000000000000000000000000000000000009",
        vec![filled(1, "0.02"), resting(2)],
    )?;
    let client = rig.client()?;
    rig.expect_sent(&client, 1, &rig.btc(OrderSide::Buy, "0.02", SHORT)?, 0)?;
    // BTC stays at 500 gross either way, so 500 USDC of ETH fits and nothing more.
    let wallet = Snap::holding("1000", "500", "0");
    let eth = rig.order("ETH", "2000", OrderSide::Sell, "0.25", wallet)?;
    rig.expect_sent(&client, 2, &eth, 0)?;
    let more = rig.order("ETH", "2000", OrderSide::Sell, "0.01", wallet)?;
    rig.expect_refused(&client, 3, &more, 0)?;
    let sol = rig.order("SOL", "142.5", OrderSide::Buy, "0.1", wallet)?;
    rig.expect_refused(&client, 4, &sol, 0)?;
    assert_eq!(rig.finish()?.len(), 2);
    Ok(())
}
