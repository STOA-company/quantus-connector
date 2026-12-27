//! General ledger invariants exercised by the KB client test harness.
use std::collections::BTreeMap;

use quantus_connector::{
    kb_order_fingerprint, AttemptOutcome, ClaimDecision, ClaimRequest, KbNewOrderRequest, Market,
    Mode, OrderLedgerPort, OrderSide, ReconcileSnapshot, ReconcileStatus,
};

use crate::server::pg_ledger::{
    PgFaithfulTestLedger, ERR_ACCEPTED_EXCEEDS_REQUESTED, ERR_ACCOUNT_GENERATION_MISSING,
    ERR_ACCOUNT_MISMATCH, ERR_ATTEMPT_MISMATCH, ERR_GENERATION_REGRESSED, ERR_INTENT_NOT_FOUND,
    ERR_INVALID_STATE_TRANSITION, ERR_INVALID_UNKNOWN_RESOLUTION, ERR_RECONCILE_CONFLICT,
};
use crate::server::{clock_at, intent_key, price, qty, runtime, scope, TestResult, TEST_ACCOUNT};

#[test]
fn pg_faithful_generation_and_accepted_qty_invariants() -> TestResult {
    let (rt, (_, t0)) = (runtime()?, clock_at(0)?);
    let ledger = PgFaithfulTestLedger::new();
    let sc = scope(Market::Kr, Mode::Demo);
    let req = KbNewOrderRequest::limit("005930", OrderSide::Buy, qty("2")?, price("70000", "KRW")?);
    let k1 = intent_key("005930", OrderSide::Buy, 301);
    let c1 = ClaimRequest {
        intent_key: k1.clone(),
        fingerprint: kb_order_fingerprint(&sc, &k1, &req, None)?,
        client_order_id: k1.client_order_id(),
        requested_qty: qty("2")?,
        order_currency: qb_types::Currency::new("KRW")?,
        generation: 1,
        claimed_at: t0,
    };
    assert_eq!(
        rt.block_on(ledger.claim_sending(&c1))
            .err()
            .map(|e| e.reason),
        Some(ERR_ACCOUNT_GENERATION_MISSING.to_owned())
    );

    ledger.set_account_generation(TEST_ACCOUNT, 2)?;
    assert_eq!(
        ledger
            .set_account_generation(TEST_ACCOUNT, 1)
            .err()
            .map(|e| e.reason),
        Some(ERR_GENERATION_REGRESSED.to_owned())
    );

    let c2 = ClaimRequest {
        generation: 2,
        ..c1
    };
    assert_eq!(
        rt.block_on(ledger.claim_sending(&c2))?,
        ClaimDecision::Claimed { attempt_id: 1 }
    );
    let over_accept = AttemptOutcome::Accepted {
        vendor_id: "0008901".to_owned(),
        accepted_qty: qty("3")?,
        observed_at: t0,
    };
    assert_eq!(
        rt.block_on(ledger.record_outcome(&k1, 1, &over_accept))
            .err()
            .map(|e| e.reason),
        Some(ERR_ACCEPTED_EXCEEDS_REQUESTED.to_owned())
    );
    let valid_accept = AttemptOutcome::Accepted {
        vendor_id: "0008901".to_owned(),
        accepted_qty: qty("2")?,
        observed_at: t0,
    };
    assert_eq!(
        rt.block_on(ledger.record_outcome(&k1, 99, &valid_accept))
            .err()
            .map(|e| e.reason),
        Some(ERR_ATTEMPT_MISMATCH.to_owned())
    );
    Ok(())
}

#[test]
fn pg_faithful_reconcile_vendor_account_and_resolve_invariants() -> TestResult {
    let (rt, (_, t0), (_, t1)) = (runtime()?, clock_at(0)?, clock_at(10)?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;
    let k_ok = intent_key("005930", OrderSide::Buy, 302);
    let k_absent = intent_key("005930", OrderSide::Buy, 303);
    ledger.seed_accepted(&k_ok, "0008901", "2", "KRW", t0)?;

    let bad_vendor_snap = ReconcileSnapshot {
        account_id: TEST_ACCOUNT.to_owned(),
        vendor_id: "8901".to_owned(),
        client_order_id: k_ok.client_order_id(),
        accepted_qty: qty("2")?,
        cumulative_filled: qty("2")?,
        confirmed_cancelled: qty("0")?,
        open_remaining: qty("0")?,
        status: ReconcileStatus::Closed,
        fills: BTreeMap::new(),
        cancels: BTreeMap::new(),
        pages_fetched: 1,
        last_observed_at: t1,
    };
    assert_eq!(
        rt.block_on(ledger.save_reconcile(&k_ok, &bad_vendor_snap))
            .err()
            .map(|e| e.reason),
        Some(ERR_RECONCILE_CONFLICT.to_owned())
    );
    let wrong_acct_snap = ReconcileSnapshot {
        account_id: "acct-other-99".to_owned(),
        vendor_id: "0008901".to_owned(),
        ..bad_vendor_snap
    };
    assert_eq!(
        rt.block_on(ledger.save_reconcile(&k_ok, &wrong_acct_snap))
            .err()
            .map(|e| e.reason),
        Some(ERR_ACCOUNT_MISMATCH.to_owned())
    );
    assert_eq!(
        ledger
            .resolve_unknown(&k_ok, "confirmed_not_sent")
            .err()
            .map(|e| e.reason),
        Some(ERR_INVALID_STATE_TRANSITION.to_owned())
    );
    assert_eq!(
        ledger
            .resolve_unknown(&k_ok, "bogus")
            .err()
            .map(|e| e.reason),
        Some(ERR_INVALID_UNKNOWN_RESOLUTION.to_owned())
    );
    assert_eq!(
        ledger
            .resolve_unknown(&k_absent, "confirmed_not_sent")
            .err()
            .map(|e| e.reason),
        Some(ERR_INTENT_NOT_FOUND.to_owned())
    );
    Ok(())
}
