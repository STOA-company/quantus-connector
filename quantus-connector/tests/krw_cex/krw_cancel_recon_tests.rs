//! Bithumb and Korbit cancels reconcile against the original order before any wire call.
//!
//! Same contract as Upbit: the cancel claim carries the parent's open remaining quantity
//! (never a blind `qty=0`), links to the parent with cumulative attribution, and refuses
//! a missing, unconfirmed, closed, or mismatched (symbol, side, quantity, order id) parent.
use std::collections::BTreeMap;

use qb_types::{time::FixedClock, Currency, Qty};
use quantus_connector::{
    krw_cancel_fingerprint, krw_order_fingerprint, parse_wire_decimal, BithumbConfig,
    BithumbOrderClient, CancelAttributionMode, IntentKey, KorbitConfig, KorbitOrderClient,
    KrwCancelOrderRequest, KrwCancelOutcome, KrwCancelSubmitOutcome, KrwNewOrderRequest,
    KrwOrderError, KrwScope, KrwVenue, KrwWriteGuard, LedgerRecord, LedgerState, OrderSide,
    ReconcileSnapshot, ReconcileStatus,
};

use crate::{
    ledger::{allow_policy, approval_for, demo_scope, make_intent, MemLedger},
    server::{deadline_5s, instant_at, json_ok, run_async, test_creds, MockKrwServer, MockReply},
};

type TestResult = Result<(), Box<dyn std::error::Error>>;
const VENUES: [KrwVenue; 2] = [KrwVenue::Bithumb, KrwVenue::Korbit];

fn vendor_id(venue: KrwVenue) -> &'static str {
    if venue == KrwVenue::Bithumb {
        "bt-ord-1"
    } else {
        "200"
    }
}

fn cancel_ack(venue: KrwVenue) -> MockReply {
    if venue == KrwVenue::Bithumb {
        json_ok(r#"{"order_id":"bt-ord-1","created_at":"2026-08-30T09:00:01+09:00"}"#)
    } else {
        json_ok(r#"{"success":true}"#)
    }
}

fn qty(s: &str) -> Result<Qty, Box<dyn std::error::Error>> {
    Ok(Qty::parse(s)?)
}

fn accepted(venue: KrwVenue) -> Result<LedgerState, Box<dyn std::error::Error>> {
    Ok(LedgerState::Accepted {
        vendor_id: vendor_id(venue).to_owned(),
        accepted_qty: qty("0.01")?,
        observed_at: instant_at(crate::server::BASE_UNIX_SECS)?,
    })
}

fn snapshot(
    venue: KrwVenue,
    open_remaining: &str,
    status: ReconcileStatus,
) -> Result<ReconcileSnapshot, Box<dyn std::error::Error>> {
    Ok(ReconcileSnapshot {
        account_id: "acct-krw-1".to_owned(),
        client_order_id: "cid-parent-1".to_owned(),
        vendor_id: vendor_id(venue).to_owned(),
        accepted_qty: qty("0.01")?,
        cumulative_filled: qty("0.004")?,
        confirmed_cancelled: qty("0")?,
        open_remaining: qty(open_remaining)?,
        fills: BTreeMap::new(),
        cancels: BTreeMap::new(),
        status,
        pages_fetched: 1,
        last_observed_at: instant_at(crate::server::BASE_UNIX_SECS)?,
    })
}

/// Original BTC/KRW buy of 0.01 recorded by the store.
fn parent(
    scope: &KrwScope,
    state: LedgerState,
    reconciled: Option<ReconcileSnapshot>,
) -> Result<LedgerRecord, Box<dyn std::error::Error>> {
    let key = make_intent("p-r1", "BTC/KRW", OrderSide::Buy, 1);
    let order = KrwNewOrderRequest::limit(
        "BTC/KRW",
        OrderSide::Buy,
        parse_wire_decimal("0.01").ok_or("dec")?,
        parse_wire_decimal("50000000").ok_or("dec")?,
    );
    Ok(LedgerRecord {
        fingerprint: krw_order_fingerprint(scope, &key, &order)?,
        intent_key: key,
        client_order_id: "cid-parent-1".to_owned(),
        requested_qty: qty("0.01")?,
        order_currency: Currency::new("KRW")?,
        generation: 1,
        attempt_id: 1,
        state,
        reconciled,
    })
}

struct Attempt {
    result: Result<KrwCancelSubmitOutcome, KrwOrderError>,
    ledger: MemLedger,
    cancel_key: IntentKey,
    wire_calls: usize,
}

/// Seeds `seed` (if any) and cancels `vendor` on `symbol` with a cancel intent on
/// `cancel_symbol`/`cancel_side`, returning the outcome and every observed side effect.
async fn attempt(
    venue: KrwVenue,
    seed: Option<LedgerRecord>,
    replies: Vec<MockReply>,
    (cancel_symbol, cancel_side): (&str, OrderSide),
    (symbol, vendor): (&str, &str),
) -> Result<Attempt, Box<dyn std::error::Error>> {
    let srv = MockKrwServer::start(replies)?;
    let now = instant_at(crate::server::BASE_UNIX_SECS)?;
    let clock = FixedClock(now);
    let scope = demo_scope(venue);
    let policy = allow_policy(venue, "5000000")?;
    let ledger = MemLedger::new();
    if let Some(rec) = seed {
        ledger.insert(rec);
    }
    let parent_key = make_intent("p-r1", "BTC/KRW", OrderSide::Buy, 1);
    let cancel_key = make_intent("p-c1", cancel_symbol, cancel_side, 2);
    let request = KrwCancelOrderRequest::new(parent_key, symbol, vendor);
    let ap = approval_for(
        &cancel_key,
        krw_cancel_fingerprint(&scope, &cancel_key, &request)?,
        now,
    );
    let guard = KrwWriteGuard {
        scope: &scope,
        intent_key: &cancel_key,
        policy: &policy,
        approval: &ap,
    };
    let result = if venue == KrwVenue::Bithumb {
        let client = BithumbOrderClient::new(BithumbConfig::new(&srv.origin, test_creds()))?;
        let out = client
            .cancel_order(&guard, &request, &ledger, &clock, deadline_5s()?)
            .await;
        assert_eq!(client.live_write_calls(), 0);
        out
    } else {
        let client = KorbitOrderClient::new(KorbitConfig::new(&srv.origin, test_creds()))?;
        let out = client
            .cancel_order(&guard, &request, &ledger, &clock, deadline_5s()?)
            .await;
        assert_eq!(client.live_write_calls(), 0);
        out
    };
    let wire_calls = srv.finish()?.len();
    Ok(Attempt {
        result,
        ledger,
        cancel_key,
        wire_calls,
    })
}

/// A dispatched cancel claimed `expected` against the parent with cumulative attribution.
fn assert_linked_claim(venue: KrwVenue, run: &Attempt, expected: &str) -> TestResult {
    assert!(
        matches!(
            run.result,
            Ok(KrwCancelSubmitOutcome::Dispatched {
                outcome: KrwCancelOutcome::CancelPendingReconcile { .. },
                ..
            })
        ),
        "{venue:?}: {:?}",
        run.result
    );
    assert_eq!(run.wire_calls, 1, "{venue:?}: exactly one DELETE");
    let claims = run.ledger.cancel_claims();
    let claim = claims.first().ok_or("missing cancel claim")?;
    assert_eq!(claims.len(), 1);
    assert_eq!(claim.claim.requested_qty.value(), expected, "{venue:?}");
    assert_eq!(
        claim.parent_key,
        make_intent("p-r1", "BTC/KRW", OrderSide::Buy, 1)
    );
    assert_eq!(claim.attribution_mode, CancelAttributionMode::Cumulative);
    let row = run
        .ledger
        .get(&run.cancel_key)
        .ok_or("missing cancel row")?;
    assert_eq!(
        row.requested_qty.value(),
        expected,
        "{venue:?}: no qty=0 row"
    );
    Ok(())
}

/// Refused before any claim, ledger row, or wire call, with the venue-prefixed reason.
fn assert_refused(venue: KrwVenue, run: &Attempt, suffix: &str) {
    let want = format!("{}_{suffix}", venue.as_wire_str());
    assert!(
        matches!(&run.result, Err(KrwOrderError::PreSendRejected { reason }) if *reason == want),
        "{venue:?}: want {want}, got {:?}",
        run.result
    );
    assert_eq!(
        run.wire_calls, 0,
        "{venue:?}: {suffix} must not reach the wire"
    );
    assert!(run.ledger.cancel_claims().is_empty(), "{venue:?}: {suffix}");
    assert!(
        run.ledger.get(&run.cancel_key).is_none(),
        "{venue:?}: {suffix}"
    );
}

#[test]
fn krw_cancel_claims_original_open_qty_not_zero() -> TestResult {
    run_async(async {
        for venue in VENUES {
            let scope = demo_scope(venue);
            let seed = parent(&scope, accepted(venue)?, None)?;
            let run = attempt(
                venue,
                Some(seed),
                vec![cancel_ack(venue)],
                ("BTC/KRW", OrderSide::Buy),
                ("BTC/KRW", vendor_id(venue)),
            )
            .await?;
            assert_linked_claim(venue, &run, "0.01")?;
        }
        Ok(())
    })
}

#[test]
fn krw_cancel_after_partial_fill_claims_reconciled_remaining() -> TestResult {
    run_async(async {
        for venue in VENUES {
            let scope = demo_scope(venue);
            let snap = snapshot(venue, "0.006", ReconcileStatus::Open)?;
            let seed = parent(&scope, accepted(venue)?, Some(snap))?;
            let run = attempt(
                venue,
                Some(seed),
                vec![cancel_ack(venue)],
                ("BTC/KRW", OrderSide::Buy),
                ("BTC/KRW", vendor_id(venue)),
            )
            .await?;
            assert_linked_claim(venue, &run, "0.006")?;
        }
        Ok(())
    })
}

#[test]
fn krw_cancel_refuses_symbol_side_and_order_id_mismatch() -> TestResult {
    run_async(async {
        for venue in VENUES {
            let scope = demo_scope(venue);
            let cases = [
                (
                    ("ETH/KRW", OrderSide::Buy),
                    ("BTC/KRW", vendor_id(venue)),
                    "cancel_parent_mismatch",
                ),
                (
                    ("ETH/KRW", OrderSide::Buy),
                    ("ETH/KRW", vendor_id(venue)),
                    "cancel_symbol_mismatch",
                ),
                (
                    ("BTC/KRW", OrderSide::Sell),
                    ("BTC/KRW", vendor_id(venue)),
                    "cancel_parent_mismatch",
                ),
                (
                    ("BTC/KRW", OrderSide::Buy),
                    ("BTC/KRW", "999999"),
                    "cancel_order_id_mismatch",
                ),
            ];
            for (cancel, target, suffix) in cases {
                let seed = parent(&scope, accepted(venue)?, None)?;
                let run = attempt(venue, Some(seed), vec![], cancel, target).await?;
                assert_refused(venue, &run, suffix);
            }
        }
        Ok(())
    })
}

#[test]
fn krw_cancel_refuses_non_positive_or_oversized_remaining_qty() -> TestResult {
    run_async(async {
        for venue in VENUES {
            let scope = demo_scope(venue);
            for remaining in ["0", "0.000", "-0.001", "0.02"] {
                let snap = snapshot(venue, remaining, ReconcileStatus::Open)?;
                let seed = parent(&scope, accepted(venue)?, Some(snap))?;
                let run = attempt(
                    venue,
                    Some(seed),
                    vec![],
                    ("BTC/KRW", OrderSide::Buy),
                    ("BTC/KRW", vendor_id(venue)),
                )
                .await?;
                assert_refused(venue, &run, "cancel_parent_mismatch");
            }
        }
        Ok(())
    })
}

#[test]
fn krw_cancel_refuses_missing_unconfirmed_or_closed_parent() -> TestResult {
    run_async(async {
        for venue in VENUES {
            let scope = demo_scope(venue);
            let at = instant_at(crate::server::BASE_UNIX_SECS)?;
            let unknown = LedgerState::Unknown {
                reason: "timeout".to_owned(),
                observed_at: at,
            };
            let closed = snapshot(venue, "0", ReconcileStatus::Closed)?;
            let seeds = [
                (None, "cancel_original_order_not_in_ledger"),
                (
                    Some(parent(&scope, LedgerState::Sending, None)?),
                    "cancel_unconfirmed_parent",
                ),
                (
                    Some(parent(&scope, unknown, None)?),
                    "cancel_unconfirmed_parent",
                ),
                (
                    Some(parent(&scope, accepted(venue)?, Some(closed))?),
                    "cancel_order_already_closed",
                ),
            ];
            for (seed, suffix) in seeds {
                let run = attempt(
                    venue,
                    seed,
                    vec![],
                    ("BTC/KRW", OrderSide::Buy),
                    ("BTC/KRW", vendor_id(venue)),
                )
                .await?;
                assert_refused(venue, &run, suffix);
            }
        }
        Ok(())
    })
}
