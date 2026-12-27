//! Self-tests proving `PgFaithfulTestLedger` enforces PostgreSQL 16 ledger invariants 1:1.
#[path = "common/pg_faithful_fixtures.rs"]
pub(crate) mod fixtures;
#[path = "common/pg_faithful_ledger.rs"]
pub(crate) mod ledger;

use fixtures::{
    accepted, cancel, cancel_snap, claim, expect_err, fill, fill_snap, key, rejected, rt, snap,
    summary_snap, ts, unknown, TestResult,
};
use ledger::{
    PgFaithfulTestLedger, ERR_ACCEPTED_EXCEEDS_REQUESTED, ERR_ACCOUNT_FROZEN_UNKNOWN,
    ERR_ACCOUNT_GENERATION_MISSING, ERR_ACCOUNT_MISMATCH, ERR_ATTEMPT_MISMATCH,
    ERR_GENERATION_REGRESSED, ERR_INTENT_NOT_FOUND, ERR_INVALID_STATE_TRANSITION,
    ERR_INVALID_UNKNOWN_RESOLUTION, ERR_RECONCILE_CONFLICT,
};
use qb_types::Qty;
use quantus_connector::{
    AttemptOutcome,
    ClaimDecision::{self, AlreadyClaimed, Claimed, Conflict, GenerationMismatch},
    ClaimRequest, IntentKey, LedgerError, LedgerRecord, LedgerState, OrderLedgerPort,
    ReconcileSnapshot,
    ReconcileStatus::{Closed, Open},
};

const EPS_1E28: &str = "0.0000000000000000000000000001";

struct Harness {
    r: tokio::runtime::Runtime,
    db: PgFaithfulTestLedger,
}

impl Harness {
    fn new() -> Result<Self, std::io::Error> {
        Ok(Self {
            r: rt()?,
            db: PgFaithfulTestLedger::new(),
        })
    }
    fn claim_s(&self, c: &ClaimRequest) -> Result<ClaimDecision, LedgerError> {
        self.r.block_on(self.db.claim_sending(c))
    }
    fn outcome(
        &self,
        k: &IntentKey,
        id: u64,
        o: &AttemptOutcome,
    ) -> Result<LedgerRecord, LedgerError> {
        self.r.block_on(self.db.record_outcome(k, id, o))
    }
    fn save(&self, k: &IntentKey, s: &ReconcileSnapshot) -> Result<LedgerRecord, LedgerError> {
        self.r.block_on(self.db.save_reconcile(k, s))
    }
    fn rec_of(&self, k: &IntentKey) -> Option<ReconcileSnapshot> {
        self.db.record_for(k).and_then(|r| r.reconciled)
    }
}

#[test]
fn acceptance_vendor_mismatch_rejected_and_partial_to_full_passes() -> TestResult {
    let (h, k) = (Harness::new()?, key("acct-vendor-01", 1));
    let (t0, t1, t2) = (ts(0)?, ts(10)?, ts(20)?);
    h.db.set_account_generation("acct-vendor-01", 1)?;

    assert_eq!(
        h.claim_s(&claim(&k, 'a', "10", 1, t0)?)?,
        Claimed { attempt_id: 1 }
    );
    h.outcome(&k, 1, &accepted("mkt:5001", "10", t0)?)?;

    let (f1, q4) = (fill("exec-1", "4", "72500", 1)?, ("10", "4", "0", "6"));
    let wrong = fill_snap(&k, "itg:90001", q4, Open, t1, f1.clone())?;
    expect_err(h.save(&k, &wrong), ERR_RECONCILE_CONFLICT);
    assert!(h.db.record_for(&k).ok_or("missing")?.reconciled.is_none());

    let open = h.save(&k, &fill_snap(&k, "mkt:5001", q4, Open, t1, f1)?)?;
    assert_eq!(open.reconciled.as_ref().map(|s| s.status), Some(Open));

    let (f2, q10) = (fill("exec-2", "6", "72600", 2)?, ("10", "10", "0", "0"));
    let full = fill_snap(&k, "mkt:5001", q10, Closed, t2, f2)?;
    let rec = h.save(&k, &full)?.reconciled.ok_or("missing closed")?;
    assert_eq!((rec.status, rec.fills.len()), (Closed, 2));
    assert_eq!(h.r.block_on(h.db.load_record(&k))?, h.db.record_for(&k));

    let reopen = summary_snap(&k, "mkt:5001", q10, Open, t2)?;
    expect_err(h.save(&k, &reopen), ERR_RECONCILE_CONFLICT);
    assert_eq!(h.db.save_reconcile_calls(), 4);
    Ok(())
}

#[test]
fn reconcile_rejects_qty_mismatch_conservation_and_cross_account() -> TestResult {
    let (h, k) = (Harness::new()?, key("acct-math-01", 1));
    let (t0, t1) = (ts(0)?, ts(10)?);
    h.db.seed_accepted(&k, "mkt:5002", "10", "KRW", t0)?;

    for (qtys, st) in [
        (("9", "4", "0", "5"), Open),
        (("10", "4", "0", "5"), Open),
        (("10", "9", "0", "1"), Closed),
    ] {
        let bad = summary_snap(&k, "mkt:5002", qtys, st, t1)?;
        expect_err(h.save(&k, &bad), ERR_RECONCILE_CONFLICT);
    }

    let mut wrong_acct = summary_snap(&k, "mkt:5002", ("10", "4", "0", "6"), Open, t1)?;
    wrong_acct.account_id = "acct-other".to_owned();
    expect_err(h.save(&k, &wrong_acct), ERR_ACCOUNT_MISMATCH);

    let k2 = key("acct-math-01", 2);
    h.db.seed_accepted(&k2, "mkt:5003", "10", "KRW", t0)?;
    let sum = summary_snap(&k2, "mkt:5003", ("10", "6", "4", "0"), Closed, t1)?;
    assert!(h.save(&k2, &sum).is_ok());
    Ok(())
}

#[test]
fn reconcile_rejects_monotonicity_regression_and_event_conflicts() -> TestResult {
    let (h, k, v) = (Harness::new()?, key("acct-mono-01", 1), "mkt:5004");
    let (t0, t1) = (ts(0)?, ts(10)?);
    h.db.seed_accepted(&k, v, "10", "KRW", t0)?;

    let q_open = ("10", "4", "1", "5");
    let (fa, ca) = (fill("exec-a", "4", "72500", 1)?, cancel("canc-a", "1", 2)?);
    h.save(&k, &snap(&k, v, q_open, Open, t1, vec![fa], vec![ca])?)?;

    let bad_f = fill("exec-a", "4", "99999", 1)?;
    let bad_c = cancel("canc-a", "2", 2)?;
    let short_f = fill("exec-b", "1", "72500", 3)?;
    for bad in [
        summary_snap(&k, v, ("10", "3", "1", "6"), Open, t1)?,
        summary_snap(&k, v, ("10", "5", "0", "5"), Open, t1)?,
        summary_snap(&k, v, q_open, Open, ts(9)?)?,
        fill_snap(&k, v, q_open, Open, t1, bad_f)?,
        cancel_snap(&k, v, q_open, Open, t1, bad_c)?,
        fill_snap(&k, v, ("10", "6", "1", "3"), Open, t1, short_f)?,
    ] {
        expect_err(h.save(&k, &bad), ERR_RECONCILE_CONFLICT);
    }
    Ok(())
}

#[test]
fn unknown_freezes_same_account_and_enforces_resolution_allowlist() -> TestResult {
    let (h, t0) = (Harness::new()?, ts(0)?);
    h.db.set_account_generation("acct-freeze-01", 1)?;
    h.db.set_account_generation("acct-other-01", 1)?;
    let (k1, k2, ko) = (
        key("acct-freeze-01", 1),
        key("acct-freeze-01", 2),
        key("acct-other-01", 1),
    );
    let (c1, c2, co) = (
        claim(&k1, 'a', "10", 1, t0)?,
        claim(&k2, 'b', "10", 1, t0)?,
        claim(&ko, 'c', "10", 1, t0)?,
    );

    h.claim_s(&c1)?;
    h.outcome(&k1, 1, &unknown("broker_timeout", t0))?;
    assert_eq!(h.db.unresolved_unknown_count("acct-freeze-01"), 1);
    expect_err(h.claim_s(&c2), ERR_ACCOUNT_FROZEN_UNKNOWN);
    assert!(matches!(h.claim_s(&c1)?, AlreadyClaimed(_)));
    assert_eq!(h.claim_s(&co)?, Claimed { attempt_id: 1 });

    for bad_kind in ["typo", "", " confirmed_not_sent"] {
        expect_err(
            h.db.resolve_unknown(&k1, bad_kind),
            ERR_INVALID_UNKNOWN_RESOLUTION,
        );
    }
    assert_eq!(h.db.unresolved_unknown_count("acct-freeze-01"), 1);
    expect_err(h.claim_s(&c2), ERR_ACCOUNT_FROZEN_UNKNOWN);
    expect_err(
        h.db.resolve_unknown(&k1, "reconciled_closed"),
        ERR_INVALID_STATE_TRANSITION,
    );

    h.db.resolve_unknown(&k1, "confirmed_not_sent")?;
    assert_eq!(h.db.unresolved_unknown_count("acct-freeze-01"), 0);
    expect_err(
        h.db.resolve_unknown(&k1, "confirmed_not_sent"),
        ERR_INVALID_STATE_TRANSITION,
    );
    assert_eq!(h.claim_s(&c2)?, Claimed { attempt_id: 1 });

    h.outcome(&k2, 1, &unknown("late_timeout", t0))?;
    h.db.resolve_unknown(&k2, "confirmed_rejected")?;
    assert_eq!(h.db.unresolved_unknown_count("acct-freeze-01"), 0);
    Ok(())
}

#[test]
fn sending_fencing_and_final_state_immutability_enforced() -> TestResult {
    let (h, t0) = (Harness::new()?, ts(0)?);
    let (k1, k2) = (key("acct-fence-01", 1), key("acct-fence-01", 2));
    let c1 = claim(&k1, 'a', "10", 2, t0)?;

    h.db.seed_accepted(&key("acct-seeded-other", 1), "mkt:6000", "10", "KRW", t0)?;
    expect_err(h.claim_s(&c1), ERR_ACCOUNT_GENERATION_MISSING);
    assert_eq!(h.db.set_account_generation("acct-fence-01", 2)?, 2);
    expect_err(
        h.db.set_account_generation("acct-fence-01", 1),
        ERR_GENERATION_REGRESSED,
    );

    let stale = h.claim_s(&claim(&k1, 'a', "10", 1, t0)?)?;
    assert_eq!(
        stale,
        GenerationMismatch {
            expected: 2,
            actual: 1
        }
    );
    assert_eq!(h.claim_s(&c1)?, Claimed { attempt_id: 1 });
    assert!(matches!(
        h.claim_s(&c1)?,
        AlreadyClaimed(ref rec) if rec.state == LedgerState::Sending
    ));
    let fp_conflict = h.claim_s(&claim(&k1, 'b', "10", 2, t0)?)?;
    assert_eq!(
        fp_conflict,
        Conflict {
            existing_fingerprint: c1.fingerprint
        }
    );

    let over = accepted("mkt:6001", "11", t0)?;
    expect_err(h.outcome(&k1, 99, &over), ERR_ATTEMPT_MISMATCH);
    expect_err(h.outcome(&k1, 1, &over), ERR_ACCEPTED_EXCEEDS_REQUESTED);
    h.outcome(&k1, 1, &accepted("mkt:6001", "10", t0)?)?;
    expect_err(
        h.outcome(&k1, 1, &rejected("margin", t0)),
        ERR_INVALID_STATE_TRANSITION,
    );

    h.claim_s(&claim(&k2, 'c', "10", 2, t0)?)?;
    h.outcome(&k2, 1, &rejected("margin", t0))?;
    let rs = summary_snap(&k2, "mkt:6002", ("10", "0", "10", "0"), Closed, t0)?;
    expect_err(h.save(&k2, &rs), ERR_INVALID_STATE_TRANSITION);
    assert_eq!(h.db.claim_calls(), 6);
    Ok(())
}

#[test]
fn fault_injection_fires_once_without_mutating_state() -> TestResult {
    let (h, k, t0) = (Harness::new()?, key("acct-fault-01", 1), ts(0)?);
    h.db.set_account_generation("acct-fault-01", 1)?;
    let c = claim(&k, 'd', "10", 1, t0)?;

    h.db.inject_fail_next_claim("injected_claim_error");
    expect_err(h.claim_s(&c), "injected_claim_error");
    assert!(h.db.record_for(&k).is_none());
    let ns = AttemptOutcome::NotSent {
        reason: "none".to_owned(),
        observed_at: t0,
    };
    expect_err(h.outcome(&k, 1, &ns), ERR_INTENT_NOT_FOUND);

    assert_eq!(h.claim_s(&c)?, Claimed { attempt_id: 1 });
    let acc = accepted("mkt:7001", "10", t0)?;
    h.db.inject_fail_next_record_outcome("injected_outcome_error");
    expect_err(h.outcome(&k, 1, &acc), "injected_outcome_error");
    assert_eq!(
        h.db.record_for(&k).ok_or("missing")?.state,
        LedgerState::Sending
    );
    h.outcome(&k, 1, &acc)?;

    let closed = summary_snap(&k, "mkt:7001", ("10", "10", "0", "0"), Closed, t0)?;
    h.db.inject_fail_next_save_reconcile("injected_reconcile_error");
    expect_err(h.save(&k, &closed), "injected_reconcile_error");
    assert!(h.db.record_for(&k).ok_or("missing")?.reconciled.is_none());
    assert!(h.save(&k, &closed).is_ok());
    Ok(())
}

#[test]
fn exact_numeric_rejects_subdecimal_conservation_and_event_sums() -> TestResult {
    let (h, k, v) = (Harness::new()?, key("acct-exact-01", 1), "mkt:8001");
    let (t0, t1) = (ts(0)?, ts(10)?);
    h.db.seed_accepted(&k, v, "10", "KRW", t0)?;

    let cons = summary_snap(&k, v, ("10", "10", EPS_1E28, "0"), Closed, t1)?;
    expect_err(h.save(&k, &cons), ERR_RECONCILE_CONFLICT);

    let f = vec![
        fill("f1", "10", "72500", 1)?,
        fill("f2", EPS_1E28, "72500", 2)?,
    ];
    let qf = ("10", "10", "0", "0");
    expect_err(
        h.save(&k, &snap(&k, v, qf, Closed, t1, f, vec![])?),
        ERR_RECONCILE_CONFLICT,
    );

    let c = vec![cancel("c1", "10", 1)?, cancel("c2", EPS_1E28, 2)?];
    let qc = ("10", "0", "10", "0");
    expect_err(
        h.save(&k, &snap(&k, v, qc, Closed, t1, vec![], c)?),
        ERR_RECONCILE_CONFLICT,
    );
    assert!(h.rec_of(&k).is_none());
    Ok(())
}

#[test]
fn leading_zero_vendor_id_and_summary_only_regression_invariants() -> TestResult {
    let (h, t0, t1, t2) = (Harness::new()?, ts(0)?, ts(10)?, ts(20)?);

    let k_lz = key("acct-lz-01", 1);
    h.db.seed_accepted(&k_lz, "0008901", "10", "KRW", t0)?;
    let stripped = summary_snap(&k_lz, "8901", ("10", "10", "0", "0"), Closed, t1)?;
    expect_err(h.save(&k_lz, &stripped), ERR_RECONCILE_CONFLICT);
    assert!(h.rec_of(&k_lz).is_none());

    let exact = summary_snap(&k_lz, "0008901", ("10", "10", "0", "0"), Closed, t1)?;
    let saved_lz = h.save(&k_lz, &exact)?.reconciled.ok_or("missing lz")?;
    assert_eq!(
        (saved_lz.vendor_id.as_str(), saved_lz.status),
        ("0008901", Closed)
    );

    let k_sum = key("acct-sum-01", 1);
    h.db.seed_accepted(&k_sum, "mkt:8902", "10", "KRW", t0)?;
    let init = summary_snap(&k_sum, "mkt:8902", ("10", "4", "2", "4"), Open, t1)?;
    let saved = h.save(&k_sum, &init)?.reconciled.ok_or("missing sum")?;
    assert!(saved.fills.is_empty() && saved.cancels.is_empty());

    for bad_qtys in [
        ("10", "3", "2", "5"),
        ("10", "4", "1", "5"),
        ("10", "5", "1", "4"),
    ] {
        let reg = summary_snap(&k_sum, "mkt:8902", bad_qtys, Open, t2)?;
        expect_err(h.save(&k_sum, &reg), ERR_RECONCILE_CONFLICT);
    }
    let kept = h.rec_of(&k_sum).ok_or("missing kept")?;
    assert_eq!(
        (kept.cumulative_filled, kept.confirmed_cancelled),
        (Qty::parse("4")?, Qty::parse("2")?)
    );
    assert!(kept.fills.is_empty() && kept.cancels.is_empty());

    let closed = summary_snap(&k_sum, "mkt:8902", ("10", "6", "4", "0"), Closed, t2)?;
    assert!(h.save(&k_sum, &closed).is_ok());
    Ok(())
}
#[path = "common/pg_faithful_expiry_test.rs"]
mod expiry_test;
