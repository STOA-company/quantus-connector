use rust_decimal::Decimal;
use std::sync::atomic::Ordering;

use qb_types::{time::UtcInstant, Qty};
use quantus_connector::{
    CancelAttributionMode, CancelClaimRequest, CancelLedgerPort, CancelLinkRecord, CancelLinkState,
    ClaimDecision, IntentKey, LedgerError, LedgerRecord, LedgerState, MarkCancelSentRequest,
    ReconcileSnapshot, ReconcileStatus,
};

use crate::test_ledger::{claim_sending_locked, dec_val, is_pos_dec, HlTestLedger, LedgerInner};

impl HlTestLedger {
    fn claim_cancel(
        &self,
        request: &CancelClaimRequest,
        full_remaining_only: bool,
    ) -> Result<ClaimDecision, LedgerError> {
        if !is_pos_dec(&request.claim.requested_qty.value()) {
            return Err(LedgerError::new("requested_cancel_qty_must_be_positive"));
        }
        if request.claim.intent_key == request.parent_key {
            return Err(LedgerError::new("self_cancel_link"));
        }
        self.claim_count.fetch_add(1, Ordering::AcqRel);
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        if let Some(existing_link) = guard.cancel_links.get(&request.claim.intent_key) {
            if existing_link.parent_key != request.parent_key
                || existing_link.attribution_mode != request.attribution_mode
            {
                let fp = guard
                    .records
                    .get(&request.claim.intent_key)
                    .map(|r| r.fingerprint.clone())
                    .unwrap_or_else(|| request.claim.fingerprint.clone());
                return Ok(ClaimDecision::Conflict {
                    existing_fingerprint: fp,
                });
            }
        }
        let parent_ok = guard
            .records
            .get(&request.parent_key)
            .is_some_and(|p| matches!(p.state, LedgerState::Accepted { .. }))
            && !guard.cancel_links.contains_key(&request.parent_key);
        let decision = claim_sending_locked(&mut guard, &self.next_attempt, &request.claim)?;
        if matches!(decision, ClaimDecision::Claimed { .. }) {
            if !parent_ok {
                guard.records.remove(&request.claim.intent_key);
                return Err(LedgerError::new("cancel_parent_not_accepted"));
            }
            if full_remaining_only && !is_full_remaining(&guard, request)? {
                guard.records.remove(&request.claim.intent_key);
                return Err(LedgerError::new("reconcile_conflict"));
            }
            let zero = Qty::parse("0").map_err(|_| LedgerError::new("zero_qty"))?;
            guard.cancel_links.insert(
                request.claim.intent_key.clone(),
                CancelLinkRecord {
                    cancel_key: request.claim.intent_key.clone(),
                    parent_key: request.parent_key.clone(),
                    attribution_mode: request.attribution_mode,
                    requested_cancel_qty: request.claim.requested_qty.clone(),
                    broker_cancel_id: None,
                    consumed_qty: zero,
                    link_state: CancelLinkState::Sending,
                    lease_until: None,
                    closed_evidence: None,
                },
            );
        }
        Ok(decision)
    }
}

fn is_full_remaining(
    guard: &LedgerInner,
    request: &CancelClaimRequest,
) -> Result<bool, LedgerError> {
    let parent = guard
        .records
        .get(&request.parent_key)
        .ok_or_else(|| LedgerError::new("missing_record"))?;
    let remaining = match (&parent.reconciled, &parent.state) {
        (Some(rec), _) => rec.open_remaining.value(),
        (None, LedgerState::Accepted { accepted_qty, .. }) => accepted_qty.value(),
        (
            None,
            LedgerState::Sending
            | LedgerState::NotSent { .. }
            | LedgerState::Rejected { .. }
            | LedgerState::Unknown { .. },
        ) => return Ok(false),
    };
    Ok(dec_val(&remaining)? == dec_val(&request.claim.requested_qty.value())?)
}

impl CancelLedgerPort for HlTestLedger {
    async fn claim_cancel_sending(
        &self,
        request: &CancelClaimRequest,
    ) -> Result<ClaimDecision, LedgerError> {
        self.claim_cancel(request, false)
    }

    async fn claim_full_remaining_cancel_sending(
        &self,
        request: &CancelClaimRequest,
    ) -> Result<ClaimDecision, LedgerError> {
        self.claim_cancel(request, true)
    }

    async fn mark_cancel_sent(
        &self,
        cancel_key: &IntentKey,
        input: &MarkCancelSentRequest,
    ) -> Result<CancelLinkRecord, LedgerError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        if guard.fail_next_record_outcome {
            guard.fail_next_record_outcome = false;
            return Err(LedgerError::new("injected_mark_cancel_sent_failure"));
        }
        if !is_pos_dec(&input.accepted_qty.value()) {
            return Err(LedgerError::new("mark_cancel_sent_non_positive_qty"));
        }
        let rec = guard
            .records
            .get_mut(cancel_key)
            .ok_or_else(|| LedgerError::new("missing_cancel_record"))?;
        if rec.attempt_id != input.attempt_id || !matches!(rec.state, LedgerState::Sending) {
            return Err(LedgerError::new("invalid_cancel_state"));
        }
        if dec_val(&input.accepted_qty.value())? > dec_val(&rec.requested_qty.value())? {
            return Err(LedgerError::new("accepted_exceeds_requested"));
        }
        rec.state = LedgerState::Accepted {
            vendor_id: input.vendor_id.clone(),
            accepted_qty: input.accepted_qty.clone(),
            observed_at: input.observed_at,
        };
        let link = guard
            .cancel_links
            .get_mut(cancel_key)
            .ok_or_else(|| LedgerError::new("missing_cancel_link"))?;
        if link.link_state != CancelLinkState::Sending {
            return Err(LedgerError::new("invalid_cancel_link_state"));
        }
        link.link_state = CancelLinkState::Sent;
        link.lease_until = None;
        Ok(link.clone())
    }

    async fn consume_cancel(
        &self,
        cancel_key: &IntentKey,
        broker_cancel_id: Option<&str>,
    ) -> Result<CancelLinkRecord, LedgerError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        let link = guard
            .cancel_links
            .get(cancel_key)
            .cloned()
            .ok_or_else(|| LedgerError::new("missing_cancel_link"))?;
        if link.attribution_mode == CancelAttributionMode::Cumulative && broker_cancel_id.is_some()
        {
            return Err(LedgerError::new("cumulative_forbids_broker_cancel_id"));
        }
        let parent_can = guard
            .records
            .get(&link.parent_key)
            .and_then(|p| p.reconciled.as_ref())
            .map(|r| dec_val(&r.confirmed_cancelled.value()))
            .transpose()?
            .ok_or_else(|| LedgerError::new("parent_reconcile_missing"))?;
        let req = dec_val(&link.requested_cancel_qty.value())?;
        let consumed = parent_can.min(req);
        let entry = guard
            .cancel_links
            .get_mut(cancel_key)
            .ok_or_else(|| LedgerError::new("missing_cancel_link"))?;
        entry.consumed_qty =
            Qty::parse(&consumed.normalize().to_string()).map_err(|_| LedgerError::new("qty"))?;
        if consumed == req {
            entry.link_state = CancelLinkState::Consumed;
        }
        Ok(entry.clone())
    }

    async fn close_cancel_parent_closed(
        &self,
        cancel_key: &IntentKey,
    ) -> Result<CancelLinkRecord, LedgerError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        let link = guard
            .cancel_links
            .get(cancel_key)
            .cloned()
            .ok_or_else(|| LedgerError::new("missing_cancel_link"))?;
        let parent_rec = guard
            .records
            .get(&link.parent_key)
            .and_then(|p| p.reconciled.as_ref())
            .cloned()
            .ok_or_else(|| LedgerError::new("parent_not_reconciled"))?;
        if parent_rec.status != ReconcileStatus::Closed
            || !dec_val(&parent_rec.open_remaining.value())?.is_zero()
        {
            return Err(LedgerError::new("parent_not_closed_zero"));
        }
        let parent_can = dec_val(&parent_rec.confirmed_cancelled.value())?;
        let req = dec_val(&link.requested_cancel_qty.value())?;
        let entry = guard
            .cancel_links
            .get_mut(cancel_key)
            .ok_or_else(|| LedgerError::new("missing_cancel_link"))?;
        if parent_can >= req {
            entry.consumed_qty = link.requested_cancel_qty;
            entry.link_state = CancelLinkState::Consumed;
        } else {
            entry.consumed_qty = Qty::parse(&parent_can.normalize().to_string())
                .map_err(|_| LedgerError::new("qty"))?;
            entry.link_state = CancelLinkState::SupersededParentClosed;
            entry.closed_evidence = Some("parent_closed".to_owned());
        }
        Ok(entry.clone())
    }

    async fn expire_stale_sending_for_account(
        &self,
        account_id: &str,
        now: UtcInstant,
    ) -> Result<Vec<IntentKey>, LedgerError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        let mut expired = Vec::new();
        let keys: Vec<IntentKey> = guard
            .records
            .iter()
            .filter(|(k, r)| k.account_id == account_id && matches!(r.state, LedgerState::Sending))
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            if let Some(rec) = guard.records.get_mut(&key) {
                rec.state = LedgerState::Unknown {
                    reason: "sending_lease_expired".to_owned(),
                    observed_at: now,
                };
            }
            if let Some(link) = guard.cancel_links.get_mut(&key) {
                link.link_state = CancelLinkState::Sent;
                link.lease_until = None;
            }
            expired.push(key);
        }
        Ok(expired)
    }

    async fn load_cancel_link(
        &self,
        cancel_key: &IntentKey,
    ) -> Result<Option<CancelLinkRecord>, LedgerError> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        Ok(guard.cancel_links.get(cancel_key).cloned())
    }
}

pub(crate) fn is_hl_cloid(raw: &str) -> bool {
    raw.strip_prefix("0x").is_some_and(|hex| {
        hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

pub(crate) fn account_is_frozen(guard: &LedgerInner, account_id: &str) -> bool {
    let intent_frozen = guard.records.iter().any(|(k, rec)| {
        k.account_id == account_id
            && (matches!(rec.state, LedgerState::Sending)
                || (matches!(rec.state, LedgerState::Unknown { .. })
                    && !guard.resolved_unknowns.contains(k)
                    && !guard.cancel_links.get(k).is_some_and(|cl| {
                        matches!(
                            cl.link_state,
                            CancelLinkState::Consumed
                                | CancelLinkState::SupersededParentClosed
                                | CancelLinkState::VoidNotSent
                        )
                    })))
    });
    let cancel_sending = guard.cancel_links.values().any(|cl| {
        cl.cancel_key.account_id == account_id && cl.link_state == CancelLinkState::Sending
    });
    intent_frozen || cancel_sending
}

pub(crate) fn verify_production_reconcile_invariants(
    existing: &LedgerRecord,
    snapshot: &ReconcileSnapshot,
) -> Result<(), LedgerError> {
    if existing.intent_key.account_id != snapshot.account_id
        || existing.client_order_id != snapshot.client_order_id
    {
        return Err(LedgerError::new("reconcile_account_or_cloid_mismatch"));
    }
    if matches!(
        existing.state,
        LedgerState::NotSent { .. } | LedgerState::Rejected { .. }
    ) {
        return Err(LedgerError::new("reconcile_invalid_state"));
    }
    let acc = dec_val(&snapshot.accepted_qty.value())?;
    let fil = dec_val(&snapshot.cumulative_filled.value())?;
    let can = dec_val(&snapshot.confirmed_cancelled.value())?;
    let rem = dec_val(&snapshot.open_remaining.value())?;
    if acc <= Decimal::ZERO || fil + can + rem != acc {
        return Err(LedgerError::new("reconcile_conservation_failed"));
    }
    if snapshot.status == ReconcileStatus::Closed && !rem.is_zero() {
        return Err(LedgerError::new("reconcile_closed_nonzero_remaining"));
    }
    if let Some(prev) = &existing.reconciled {
        if prev.vendor_id != snapshot.vendor_id {
            return Err(LedgerError::new("reconcile_vendor_id_changed"));
        }
        if fil < dec_val(&prev.cumulative_filled.value())?
            || can < dec_val(&prev.confirmed_cancelled.value())?
            || rem > dec_val(&prev.open_remaining.value())?
        {
            return Err(LedgerError::new("reconcile_monotonicity_violation"));
        }
        for (eid, prev_fill) in &prev.fills {
            let Some(cur) = snapshot.fills.get(eid) else {
                return Err(LedgerError::new("reconcile_prior_fill_dropped"));
            };
            if cur != prev_fill {
                return Err(LedgerError::new(
                    "reconcile_fill_conflict_or_sequence_changed",
                ));
            }
        }
        for (cid, prev_cancel) in &prev.cancels {
            let Some(cur) = snapshot.cancels.get(cid) else {
                return Err(LedgerError::new("reconcile_prior_cancel_dropped"));
            };
            if cur != prev_cancel {
                return Err(LedgerError::new("reconcile_cancel_conflict"));
            }
        }
    }
    Ok(())
}
