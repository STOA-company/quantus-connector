//! A fill must keep its budget until a wallet snapshot shows it.
use std::sync::Arc;

use quantus_connector::{HlErrorKind, HlExposureTracker, HlOrderClient, OrderSide};
use serde_json::json;

use crate::{
    exposure_harness::{at_secs, fill, filled, resting, status, Rig, Snap},
    support::{test_signer, TestResult, NOW_MS},
};

const BUY: OrderSide = OrderSide::Buy;

#[test]
fn reconciled_full_fill_blocks_the_stale_snapshot_until_a_later_one_shows_it() -> TestResult {
    let rig = Rig::new(
        "0xa200000000000000000000000000000000000001",
        vec![
            filled(1, "0.01"),
            status(1, BUY, 1, ("0.01", "0"), "filled")?,
            json!([fill(BUY, 1, 11, "0.01", 1)]),
            filled(2, "0.01"),
        ],
    )?;
    let client = rig.client()?;
    let stale = Snap::flat("500");
    let first = rig.btc(BUY, "0.01", stale)?;
    rig.expect_sent(&client, 1, &first, 0)?;
    rig.expect_refused(&client, 2, &rig.btc(BUY, "0.01", stale)?, 0)?;

    // Reconciled at +2s as fully filled at +1s: the position is open, so nothing is released.
    rig.reconcile(1, &first, 2)?;
    rig.expect_refused(&client, 2, &rig.btc(BUY, "0.01", stale)?, 3)?;
    // Read by us after the fill, but the exchange state is from before it.
    let mut lagging = rig.btc(BUY, "0.01", stale.at(4))?;
    lagging.exposure.exchange_time_ms = NOW_MS + 1_000;
    rig.expect_refused(&client, 2, &lagging, 4)?;
    // Exchange time is later, but we read it before learning of the fill: refused.
    let mut early = rig.btc(BUY, "0.01", stale)?;
    early.exposure.exchange_time_ms = NOW_MS + 5_000;
    rig.expect_refused(&client, 2, &early, 4)?;

    // The updated snapshot shows the 500 USDC position: still full.
    let full = Snap::holding("500", "500", "0.01").at(5);
    rig.expect_refused(&client, 2, &rig.btc(BUY, "0.01", full)?, 5)?;
    // A later snapshot after the position was closed elsewhere frees the budget again.
    rig.expect_sent(&client, 2, &rig.btc(BUY, "0.01", stale.at(6))?, 6)?;
    // Using a newer snapshot must not make the old one spendable again.
    rig.expect_refused(&client, 3, &rig.btc(BUY, "0.01", stale)?, 6)?;
    assert_eq!(rig.finish()?.len(), 4);
    Ok(())
}

#[test]
fn partial_fill_then_cancel_releases_only_the_cancelled_part() -> TestResult {
    let rig = Rig::new(
        "0xa200000000000000000000000000000000000002",
        vec![
            resting(1),
            status(1, BUY, 1, ("0.02", "0.015"), "open")?,
            json!([fill(BUY, 1, 11, "0.005", 1)]),
            status(1, BUY, 1, ("0.02", "0.015"), "canceled")?,
            json!([fill(BUY, 1, 11, "0.005", 1)]),
            resting(2),
        ],
    )?;
    let client = rig.client()?;
    let stale = Snap::flat("1000");
    let first = rig.btc(BUY, "0.02", stale)?;
    rig.expect_sent(&client, 1, &first, 0)?;

    // Still open: filled and working parts together keep the full 1x.
    rig.reconcile(1, &first, 2)?;
    rig.expect_refused(&client, 2, &rig.btc(BUY, "0.001", stale)?, 3)?;

    // Cancelled: 0.015 is free again, the filled 0.005 is not.
    rig.reconcile(1, &first, 4)?;
    rig.expect_refused(&client, 2, &rig.btc(BUY, "0.0151", stale)?, 5)?;
    rig.expect_sent(&client, 3, &rig.btc(BUY, "0.015", stale)?, 5)?;
    assert_eq!(rig.finish()?.len(), 6);
    Ok(())
}

#[test]
fn zero_fill_cancellation_releases_everything() -> TestResult {
    let rig = Rig::new(
        "0xa200000000000000000000000000000000000003",
        vec![
            resting(1),
            status(1, BUY, 1, ("0.02", "0.02"), "canceled")?,
            json!([]),
            resting(2),
        ],
    )?;
    let client = rig.client()?;
    let snap = Snap::flat("1000");
    let first = rig.btc(BUY, "0.02", snap)?;
    rig.expect_sent(&client, 1, &first, 0)?;
    rig.expect_refused(&client, 2, &rig.btc(BUY, "0.02", snap)?, 0)?;
    rig.reconcile(1, &first, 2)?;
    rig.expect_sent(&client, 2, &rig.btc(BUY, "0.02", snap)?, 3)?;
    assert_eq!(rig.finish()?.len(), 4);
    Ok(())
}

#[test]
fn reconciliation_after_a_restart_restores_the_fill_budget() -> TestResult {
    let rig = Rig::new(
        "0xa200000000000000000000000000000000000004",
        vec![
            filled(1, "0.01"),
            status(1, BUY, 1, ("0.01", "0"), "filled")?,
            json!([fill(BUY, 1, 11, "0.01", 1)]),
        ],
    )?;
    let stale = Snap::flat("500");
    let first = rig.btc(BUY, "0.01", stale)?;
    // The previous process had its own memory.
    let old_tracker = Arc::new(HlExposureTracker::new());
    let old = HlOrderClient::new(
        rig.config().with_exposure_tracker(Arc::clone(&old_tracker)),
        test_signer(false)?,
    )?;
    rig.expect_sent(&old, 1, &first, 0)?;

    let snapshot = rig.reconcile(1, &first, 2)?;
    rig.expect_refused(&rig.client()?, 2, &rig.btc(BUY, "0.01", stale)?, 3)?;
    // An injected tracker gets the same result explicitly.
    old_tracker.apply_reconciled(&rig.target(1, &first), &snapshot)?;
    rig.expect_refused(&old, 2, &rig.btc(BUY, "0.01", stale)?, 3)?;
    assert_eq!(rig.finish()?.len(), 3);
    Ok(())
}

#[test]
fn snapshots_from_before_writer_ownership_never_add_exposure() -> TestResult {
    let rig = Rig::new(
        "0xa200000000000000000000000000000000000005",
        vec![filled(1, "0.01"), filled(2, "0.01")],
    )?;
    let client = HlOrderClient::new(
        rig.config().with_exposure_owner_since(at_secs(0)?),
        test_signer(false)?,
    )?;
    let reason = rig.expect_refused(&client, 1, &rig.btc(BUY, "0.01", Snap::flat("1000"))?, 1)?;
    assert_eq!(reason, "hl_exposure_predates_writer_ownership");
    // Closing risk stays possible with the snapshot at hand.
    let mut close = rig.btc(
        OrderSide::Sell,
        "0.01",
        Snap::holding("1000", "500", "0.01"),
    )?;
    close.reduce_only = true;
    rig.expect_sent(&client, 2, &close, 1)?;
    // The exchange clock may lead ours by 5 s, so only a later exchange time proves ownership.
    let owned = rig.btc(BUY, "0.01", Snap::flat("1000").at(6))?;
    rig.expect_sent(&client, 3, &owned, 6)?;
    assert_eq!(rig.finish()?.len(), 2);
    Ok(())
}

#[test]
fn client_rejects_a_configured_leverage_above_one() -> TestResult {
    let rig = Rig::new("0xa200000000000000000000000000000000000006", vec![])?;
    let cfg = rig
        .config()
        .with_max_gross_leverage(crate::support::dec("1.01")?);
    assert_eq!(
        HlOrderClient::new(cfg, test_signer(false)?)
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::LeverageLimitExceeded)
    );
    rig.finish()?;
    Ok(())
}
