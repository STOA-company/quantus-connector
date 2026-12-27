use super::*;

#[test]
fn sending_freezes_account_and_expiry_persists_before_rejected_claim() -> TestResult {
    let h = Harness::new()?;
    let first = key("acct-inflight-expiry", 1);
    let next = key("acct-inflight-expiry", 2);
    h.db.set_account_generation(&first.account_id, 1)?;
    let first_claim = claim(&first, 'a', "10", 1, ts(0)?)?;
    assert_eq!(h.claim_s(&first_claim)?, Claimed { attempt_id: 1 });
    let mut next_claim = claim(&next, 'b', "10", 1, ts(119)?)?;
    expect_err(h.claim_s(&next_claim), ERR_ACCOUNT_FROZEN_UNKNOWN);
    next_claim.claimed_at = ts(120)?;
    expect_err(h.claim_s(&next_claim), ERR_ACCOUNT_FROZEN_UNKNOWN);
    assert!(matches!(h.db.record_for(&first).ok_or("missing")?.state,
        LedgerState::Unknown { ref reason, .. } if reason == "sending_lease_expired"));
    h.db.resolve_unknown(&first, "confirmed_not_sent")?;
    assert_eq!(h.claim_s(&next_claim)?, Claimed { attempt_id: 1 });
    Ok(())
}
