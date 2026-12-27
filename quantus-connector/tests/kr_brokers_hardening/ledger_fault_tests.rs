//! Ledger failures: a broker answer that could not be stored is never reported as settled.
use quantus_connector::{
    toss_order_fingerprint, LedgerState, Market, OrderLedgerPort, OrderSide, TossNewOrderRequest,
    TossOrderClient, TossOrderError, TossOrderSubmitOutcome, TossWriteGuard,
};
use rust_decimal::Decimal;
use serde_json::json;

use crate::{
    configs::{
        approval, clock, deadline, instant, intent, ledger, policy, runtime, scope, toss, Kr,
        ACCOUNT, KR_BROKERS, NOW_SECS,
    },
    env::Env,
    matrix_reconcile_tests::{order_id, page, reconcile, row},
    pg_faithful_ledger::{
        PgFaithfulTestLedger, ERR_ACCEPTED_EXCEEDS_REQUESTED, ERR_ACCOUNT_MISMATCH,
        ERR_INVALID_STATE_TRANSITION, ERR_INVALID_UNKNOWN_RESOLUTION, ERR_RECONCILE_CONFLICT,
    },
    server::{Loopback, Reply, TestResult},
};

#[test]
fn a_failed_ledger_save_is_unknown_for_every_broker_that_saves() -> TestResult {
    // KIS answers with a read-only daily report and saves nothing.
    for venue in KR_BROKERS.into_iter().filter(|venue| *venue != Kr::Kis) {
        let reply = page(venue, &row(venue, [json!(5), json!(2), json!(3)]));
        let env = Env::new(venue, vec![reply])?;
        let book = ledger()?;
        let key = intent("005930", OrderSide::Buy, 1);
        book.seed_accepted(&key, order_id(venue), "5", "KRW", instant(NOW_SECS)?)?;
        book.inject_fail_next_save_reconcile("disk_full");
        let reason = reconcile(&env, venue, &book)?
            .err()
            .ok_or_else(|| format!("{venue:?} reported an unsaved snapshot"))?;
        assert!(reason.contains("ledger_save_failed"), "{venue:?} {reason}");
        assert_eq!(book.save_reconcile_calls(), 1, "{venue:?}");
        env.finish()?;
    }
    Ok(())
}

#[test]
fn the_ledger_refuses_snapshots_that_do_not_add_up_or_belong_elsewhere() -> TestResult {
    let reply = page(Kr::Toss, &row(Kr::Toss, [json!(5), json!(2), json!(3)]));
    let env = Env::new(Kr::Toss, vec![reply])?;
    let book = ledger()?;
    let key = intent("005930", OrderSide::Buy, 1);
    book.seed_accepted(&key, order_id(Kr::Toss), "5", "KRW", instant(NOW_SECS)?)?;
    reconcile(&env, Kr::Toss, &book)??;
    env.finish()?;
    let good = book
        .record_for(&key)
        .and_then(|record| record.reconciled)
        .ok_or("snapshot was saved")?;

    let mut foreign = good.clone();
    foreign.account_id = "another-account".to_owned();
    let mut larger = good.clone();
    larger.accepted_qty = qb_types::Qty::parse("6")?;
    larger.open_remaining = qb_types::Qty::parse("4")?;
    let mut shrunk = good;
    shrunk.cumulative_filled = qb_types::Qty::parse("1")?;
    shrunk.open_remaining = qb_types::Qty::parse("4")?;
    let rt = runtime()?;
    for (snapshot, expected) in [
        (foreign, vec![ERR_ACCOUNT_MISMATCH]),
        (
            larger,
            vec![ERR_ACCEPTED_EXCEEDS_REQUESTED, ERR_RECONCILE_CONFLICT],
        ),
        (shrunk, vec![ERR_RECONCILE_CONFLICT]),
    ] {
        let refused = rt
            .block_on(book.save_reconcile(&key, &snapshot))
            .err()
            .ok_or("a bad snapshot was saved")?;
        assert!(expected.contains(&refused.reason.as_str()), "{refused:?}");
    }
    Ok(())
}

fn submit_toss(
    origin: &str,
    book: &PgFaithfulTestLedger,
    leg: u32,
) -> TestResult<Result<TossOrderSubmitOutcome, TossOrderError>> {
    let client = TossOrderClient::new(toss(origin).with_dry_run(false))?;
    let sc = scope(Kr::Toss, Market::Kr);
    let pol = policy(&sc)?;
    let key = intent("005930", OrderSide::Buy, leg);
    let request = TossNewOrderRequest::limit("005930", OrderSide::Buy, 1, Decimal::from(70_000));
    let ok = approval(&key, toss_order_fingerprint(&sc, &request)?)?;
    let guard = TossWriteGuard {
        policy: &pol,
        approval: &ok,
        intent_key: &key,
        scope: &sc,
    };
    Ok(runtime()?.block_on(client.submit_order(&guard, &request, book, &clock()?, deadline()?)))
}

#[test]
fn an_order_is_not_sent_without_a_claim_and_an_unanswered_one_blocks_the_account() -> TestResult {
    let server = Loopback::start(Vec::new())?;
    let book = ledger()?;
    book.inject_fail_next_claim("disk_full");
    assert!(submit_toss(&server.origin, &book, 1)?.is_err());
    assert_eq!(book.claim_calls(), 1);

    // The server closes the connection: the order may or may not have arrived.
    submit_toss(&server.origin, &book, 2)??;
    let key = intent("005930", OrderSide::Buy, 2);
    let record = book.record_for(&key).ok_or("missing record")?;
    assert!(matches!(record.state, LedgerState::Unknown { .. }));
    assert_eq!(book.unresolved_unknown_count(ACCOUNT), 1);
    assert!(submit_toss(&server.origin, &book, 3)?.is_err());

    let resolve = |kind| book.resolve_unknown(&key, kind).err().map(|e| e.reason);
    let invalid = resolve("looks_fine");
    assert_eq!(invalid.as_deref(), Some(ERR_INVALID_UNKNOWN_RESOLUTION));
    assert_eq!(resolve("confirmed_not_sent"), None);
    let again = resolve("confirmed_not_sent");
    assert_eq!(again.as_deref(), Some(ERR_INVALID_STATE_TRANSITION));
    assert_eq!(book.unresolved_unknown_count(ACCOUNT), 0);
    // Only the unanswered order reached the broker.
    assert_eq!(server.finish()?.len(), 1);
    Ok(())
}

#[test]
fn an_accepted_order_whose_outcome_was_not_stored_has_no_record() -> TestResult {
    let ack = Reply::json(&json!({"result": {"orderId": "o-1"}}));
    let server = Loopback::start(vec![ack])?;
    let book = ledger()?;
    book.inject_fail_next_record_outcome("disk_full");
    let sent = submit_toss(&server.origin, &book, 1)??;
    let TossOrderSubmitOutcome::Dispatched { record, .. } = sent else {
        return Err("expected a dispatched outcome".into());
    };
    assert!(record.is_none());
    let stored = book
        .record_for(&intent("005930", OrderSide::Buy, 1))
        .ok_or("missing record")?;
    assert_eq!(stored.state, LedgerState::Sending);
    assert_eq!(server.finish()?.len(), 1);
    Ok(())
}
