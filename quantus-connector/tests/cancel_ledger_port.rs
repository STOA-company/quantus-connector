//! Offline contract tests using the shared PostgreSQL-faithful ledger.
#[path = "pg_faithful_ledger_invariants.rs"]
mod invariants;
use fixtures::{
    cancel, cancel_snap, claim, expect_err, key, rt, summary_snap, ts, unknown, TestResult,
};
use invariants::{fixtures, ledger};
use ledger::PgFaithfulTestLedger;
use qb_types::Qty;
use quantus_connector::{
    CancelAttributionMode as Mode, CancelClaimRequest, CancelLedgerPort, CancelLinkState as State,
    ClaimDecision, IntentKey, MarkCancelSentRequest, OrderLedgerPort, ReconcileStatus,
};

fn request(
    p: &IntentKey,
    n: u32,
    mode: Mode,
    at: i64,
) -> Result<CancelClaimRequest, Box<dyn std::error::Error>> {
    Ok(CancelClaimRequest {
        claim: claim(&key(&p.account_id, n), 'b', "3", 1, ts(at)?)?,
        parent_key: p.clone(),
        attribution_mode: mode,
        lease_secs: None,
    })
}

fn sent(
    r: &tokio::runtime::Runtime,
    db: &PgFaithfulTestLedger,
    c: &CancelClaimRequest,
) -> TestResult {
    assert_eq!(
        r.block_on(db.claim_cancel_sending(c))?,
        ClaimDecision::Claimed { attempt_id: 1 }
    );
    let l = r
        .block_on(db.load_cancel_link(&c.claim.intent_key))?
        .ok_or("missing sending")?;
    assert_eq!(l.link_state, State::Sending);
    assert!(l.lease_until.is_some());
    let l = r.block_on(db.mark_cancel_sent(
        &c.claim.intent_key,
        &MarkCancelSentRequest {
            attempt_id: 1,
            vendor_id: "cancel-id".into(),
            accepted_qty: Qty::parse("3")?,
            observed_at: ts(1)?,
        },
    ))?;
    assert_eq!((l.link_state, l.lease_until), (State::Sent, None));
    Ok(())
}

#[test]
fn per_cancel() -> TestResult {
    let r = rt()?;
    let db = PgFaithfulTestLedger::new();
    let parent = key("cancel-per", 1);
    db.seed_accepted(&parent, "parent", "10", "KRW", ts(0)?)?;
    let c1 = request(&parent, 2, Mode::PerCancel, 0)?;
    assert!(r
        .block_on(db.load_cancel_link(&c1.claim.intent_key))?
        .is_none());
    sent(&r, &db, &c1)?;
    r.block_on(db.save_reconcile(
        &parent,
        &cancel_snap(
            &parent,
            "parent",
            ("10", "0", "3", "7"),
            ReconcileStatus::Open,
            ts(10)?,
            cancel("cid", "3", 1)?,
        )?,
    ))?;
    let l = r.block_on(db.consume_cancel(&c1.claim.intent_key, Some("cid")))?;
    assert_eq!(l.link_state, State::Consumed);
    assert_eq!(
        r.block_on(db.consume_cancel(&c1.claim.intent_key, Some("cid")))?,
        l
    );
    expect_err(
        r.block_on(db.consume_cancel(&c1.claim.intent_key, Some("other"))),
        "reconcile monotonicity or event conflict",
    );
    let c2 = request(&parent, 3, Mode::PerCancel, 11)?;
    sent(&r, &db, &c2)?;
    expect_err(
        r.block_on(db.consume_cancel(&c2.claim.intent_key, Some("cid"))),
        "reconcile monotonicity or event conflict",
    );
    Ok(())
}

#[test]
fn boundaries_and_expiry() -> TestResult {
    let r = rt()?;
    let db = PgFaithfulTestLedger::new();
    let parent = key("cancel-per", 1);
    db.seed_accepted(&parent, "parent", "10", "KRW", ts(0)?)?;
    let c2 = request(&parent, 3, Mode::PerCancel, 11)?;
    sent(&r, &db, &c2)?;
    let other_parent = key("cancel-per", 9);
    db.seed_accepted(&other_parent, "parent-other", "10", "KRW", ts(0)?)?;
    let mut conflict = c2.clone();
    conflict.parent_key = other_parent;
    assert!(matches!(
        r.block_on(db.claim_cancel_sending(&conflict))?,
        ClaimDecision::Conflict { .. }
    ));
    conflict.parent_key = parent.clone();
    conflict.attribution_mode = Mode::Cumulative;
    assert!(matches!(
        r.block_on(db.claim_cancel_sending(&conflict))?,
        ClaimDecision::Conflict { .. }
    ));
    for lease in [0, 601] {
        let mut bad = request(&parent, 4, Mode::PerCancel, 12)?;
        bad.lease_secs = Some(lease);
        expect_err(
            r.block_on(db.claim_cancel_sending(&bad)),
            "invalid order ledger input: lease_secs",
        );
    }
    let mut wrong = request(&parent, 4, Mode::PerCancel, 12)?;
    wrong.parent_key = key("other-account", 1);
    expect_err(
        r.block_on(db.claim_cancel_sending(&wrong)),
        "reconcile account mismatch",
    );
    let mut pending = request(&parent, 4, Mode::PerCancel, 12)?;
    pending.lease_secs = Some(5);
    r.block_on(db.claim_cancel_sending(&pending))?;
    expect_err(
        r.block_on(db.mark_cancel_sent(
            &pending.claim.intent_key,
            &MarkCancelSentRequest {
                attempt_id: 2,
                vendor_id: "x".into(),
                accepted_qty: Qty::parse("3")?,
                observed_at: ts(12)?,
            },
        )),
        "attempt_id mismatch",
    );
    expect_err(
        r.block_on(db.claim_sending(&claim(&key("cancel-per", 5), 'c', "1", 1, ts(13)?)?)),
        "account_frozen_unknown",
    );
    expect_err(
        r.block_on(db.claim_cancel_sending(&request(&parent, 5, Mode::PerCancel, 13)?)),
        "account frozen pending resolution of unknown order intent",
    );
    assert_eq!(
        r.block_on(db.expire_stale_sending_for_account("cancel-per", ts(17)?))?,
        vec![pending.claim.intent_key.clone()]
    );
    db.resolve_unknown(&pending.claim.intent_key, "confirmed_not_sent")?;
    assert_eq!(
        r.block_on(db.load_cancel_link(&pending.claim.intent_key))?
            .ok_or("missing void")?
            .link_state,
        State::VoidNotSent
    );
    assert!(matches!(
        r.block_on(db.claim_cancel_sending(&request(&parent, 5, Mode::PerCancel, 18)?))?,
        ClaimDecision::Claimed { .. }
    ));

    Ok(())
}

#[test]
fn cumulative() -> TestResult {
    let r = rt()?;
    let db = PgFaithfulTestLedger::new();
    let parent = key("cancel-cumulative", 1);
    db.seed_accepted(&parent, "parent2", "10", "KRW", ts(0)?)?;
    let a = request(&parent, 2, Mode::Cumulative, 0)?;
    let b = request(&parent, 3, Mode::Cumulative, 1)?;
    sent(&r, &db, &a)?;
    sent(&r, &db, &b)?;
    r.block_on(db.save_reconcile(
        &parent,
        &summary_snap(
            &parent,
            "parent2",
            ("10", "0", "4", "6"),
            ReconcileStatus::Open,
            ts(10)?,
        )?,
    ))?;
    expect_err(
        r.block_on(db.consume_cancel(&b.claim.intent_key, Some("bad"))),
        "invalid order ledger input: cumulative_forbids_broker_cancel_id",
    );
    let second = r.block_on(db.consume_cancel(&b.claim.intent_key, None))?;
    assert_eq!(
        (second.link_state, second.consumed_qty),
        (State::Sent, Qty::parse("1")?)
    );
    assert_eq!(
        r.block_on(db.load_cancel_link(&a.claim.intent_key))?
            .ok_or("missing")?
            .link_state,
        State::Consumed
    );
    r.block_on(db.save_reconcile(
        &parent,
        &summary_snap(
            &parent,
            "parent2",
            ("10", "0", "6", "4"),
            ReconcileStatus::Open,
            ts(20)?,
        )?,
    ))?;
    assert_eq!(
        r.block_on(db.consume_cancel(&b.claim.intent_key, None))?
            .link_state,
        State::Consumed
    );

    Ok(())
}

#[test]
fn parent_closed() -> TestResult {
    let r = rt()?;
    let db = PgFaithfulTestLedger::new();
    let parent = key("cancel-close", 1);
    db.seed_accepted(&parent, "parent3", "10", "KRW", ts(0)?)?;
    let c = request(&parent, 2, Mode::PerCancel, 0)?;
    sent(&r, &db, &c)?;
    r.block_on(db.save_reconcile(
        &parent,
        &summary_snap(
            &parent,
            "parent3",
            ("10", "10", "0", "0"),
            ReconcileStatus::Closed,
            ts(10)?,
        )?,
    ))?;
    let l = r.block_on(db.close_cancel_parent_closed(&c.claim.intent_key))?;
    assert_eq!(l.link_state, State::SupersededParentClosed);
    assert!(l
        .closed_evidence
        .as_deref()
        .is_some_and(|s| s.starts_with("parent_closed:last_observed_at=")));
    Ok(())
}

#[test]
fn cancel_link_rejects_reconcile_and_terminal_unknown_unfreezes() -> TestResult {
    for (account, cancelled, expected) in [
        ("unknown-consumed", "3", State::Consumed),
        ("unknown-closed", "0", State::SupersededParentClosed),
    ] {
        let r = rt()?;
        let db = PgFaithfulTestLedger::new();
        let parent = key(account, 1);
        db.seed_accepted(&parent, "parent", "10", "KRW", ts(0)?)?;
        let c = request(&parent, 2, Mode::Cumulative, 0)?;
        r.block_on(db.claim_cancel_sending(&c))?;
        r.block_on(db.record_outcome(&c.claim.intent_key, 1, &unknown("lost_ack", ts(1)?)))?;
        assert_eq!(db.unresolved_unknown_count(account), 1);
        let snap = summary_snap(
            &parent,
            "parent",
            ("10", "10", "0", "0"),
            ReconcileStatus::Closed,
            ts(10)?,
        )?;
        expect_err(
            r.block_on(db.save_reconcile(&c.claim.intent_key, &snap)),
            "forbid_reconcile_on_cancel_link",
        );
        let filled = if cancelled == "3" { "7" } else { "10" };
        let snap = summary_snap(
            &parent,
            "parent",
            ("10", filled, cancelled, "0"),
            ReconcileStatus::Closed,
            ts(10)?,
        )?;
        r.block_on(db.save_reconcile(&parent, &snap))?;
        let link = if cancelled == "3" {
            r.block_on(db.consume_cancel(&c.claim.intent_key, None))?
        } else {
            r.block_on(db.close_cancel_parent_closed(&c.claim.intent_key))?
        };
        assert_eq!(link.link_state, expected);
        assert_eq!(db.unresolved_unknown_count(account), 0);
    }
    Ok(())
}
