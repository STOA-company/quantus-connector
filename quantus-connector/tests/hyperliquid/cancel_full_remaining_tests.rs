//! A cancel removes the whole order on the exchange, so only the whole remainder may be approved
//!.
use quantus_connector::{
    CancelLedgerPort, CancelLinkState, HlCancelSubmitOutcome, HlErrorKind, OrderSide,
};
use serde_json::json;

use crate::{
    exposure_harness::{fill, order_intent, resting, status, Rig, Snap},
    support::{hl_intent, TestResult},
};

const BUY: OrderSide = OrderSide::Buy;

fn success() -> serde_json::Value {
    json!({ "status": "ok", "response": { "type": "cancel", "data": { "statuses": ["success"] } } })
}

#[test]
fn partial_cancel_is_refused_on_both_identifiers_without_claim_or_http() -> TestResult {
    let rig = Rig::new(
        "0xa300000000000000000000000000000000000001",
        vec![resting(77)],
    )?;
    let client = rig.client()?;
    let order = rig.btc(BUY, "0.01", Snap::flat("1000"))?;
    rig.expect_sent(&client, 1, &order, 0)?;
    let parent = order_intent(1, &order);
    let claims = rig.ledger.claim_calls();
    for (leg, qty) in [(100, "0.001"), (101, "0.00999"), (102, "0.011")] {
        for res in [
            rig.cancel_by_oid(&client, (leg, &parent), qty, 77)?,
            rig.cancel_by_cloid(&client, (leg, &parent), qty)?,
        ] {
            let err = res.err().ok_or("partial cancel was accepted")?;
            assert_eq!(err.kind, HlErrorKind::InvalidOrderSpec);
            assert_eq!(err.reason, "hl_cancel_requires_full_parent_remaining");
        }
    }
    assert_eq!(rig.ledger.claim_calls(), claims);
    assert_eq!(rig.finish()?.len(), 1);
    Ok(())
}

#[test]
fn cancel_follows_the_reconciled_remainder_and_attributes_a_racing_fill() -> TestResult {
    let rig = Rig::new(
        "0xa300000000000000000000000000000000000002",
        vec![
            resting(78),
            status(1, BUY, 78, ("0.01", "0.008"), "open")?,
            json!([fill(BUY, 78, 1, "0.002", 1)]),
            success(),
            // 0.003 more filled before the cancel arrived.
            status(1, BUY, 78, ("0.01", "0.005"), "canceled")?,
            json!([fill(BUY, 78, 1, "0.002", 1), fill(BUY, 78, 2, "0.003", 2)]),
        ],
    )?;
    let client = rig.client()?;
    let order = rig.btc(BUY, "0.01", Snap::flat("1000"))?;
    rig.expect_sent(&client, 1, &order, 0)?;
    let parent = order_intent(1, &order);
    rig.reconcile(1, &order, 2)?;

    // The original size is no longer the remainder.
    let stale = rig.cancel_by_oid(&client, (100, &parent), "0.01", 78)?;
    assert_eq!(
        stale.err().map(|e| e.kind),
        Some(HlErrorKind::InvalidOrderSpec)
    );
    let sent = rig.cancel_by_oid(&client, (101, &parent), "0.008", 78)?;
    assert!(matches!(sent, Ok(HlCancelSubmitOutcome::Accepted { .. })));

    let snap = rig.reconcile(1, &order, 3)?;
    assert_eq!(snap.cumulative_filled.value(), "0.005");
    assert_eq!(snap.confirmed_cancelled.value(), "0.005");
    let link = rig.rt.block_on(
        rig.ledger
            .close_cancel_parent_closed(&hl_intent("BTC", BUY, 101)),
    )?;
    assert_eq!(link.link_state, CancelLinkState::SupersededParentClosed);
    assert_eq!(link.consumed_qty.value(), "0.005");
    assert_eq!(rig.finish()?.len(), 6);
    Ok(())
}
