use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
};

use qb_types::time::UtcInstant;

use quantus_connector::{
    AttemptOutcome, CancelLinkRecord, CancelLinkState, ClaimDecision, ClaimRequest, IntentKey,
    LedgerError, LedgerRecord, LedgerState, OrderLedgerPort, PayloadFingerprint, ReconcileSnapshot,
    ReconcileStatus,
};
use rust_decimal::Decimal;

#[derive(Default)]
pub(crate) struct LedgerInner {
    pub(crate) records: BTreeMap<IntentKey, LedgerRecord>,
    pub(crate) cancel_links: BTreeMap<IntentKey, CancelLinkRecord>,
    pub(crate) generations: BTreeMap<String, u64>,
    pub(crate) signer_nonces: BTreeMap<String, u64>,
    pub(crate) cloids_by_acct: BTreeMap<(String, String), IntentKey>,
    pub(crate) resolved_unknowns: BTreeSet<IntentKey>,
    pub(crate) fail_next_record_outcome: bool,
    pub(crate) disable_durable_nonce: bool,
}

/// In-memory `OrderLedgerPort + CancelLedgerPort` matching PostgreSQL constraints:
/// positive `requested_qty > 0` and `accepted_qty > 0`, `accepted_qty <= requested_qty`,
/// `order_cancel_links` cumulative attribution & parent-closed superseding, durable per-signer
/// monotonic nonce high-water storage, `Sending -> Accepted` coordinated HL recovery, and
/// `order_unknown_resolutions` trigger enforcement.
pub struct HlTestLedger {
    pub(crate) inner: Mutex<LedgerInner>,
    pub(crate) next_attempt: AtomicUsize,
    pub(crate) claim_count: AtomicUsize,
}

impl HlTestLedger {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(LedgerInner::default()),
            next_attempt: AtomicUsize::new(1),
            claim_count: AtomicUsize::new(0),
        }
    }

    pub fn set_generation(&self, account_id: &str, generation: u64) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.generations.insert(account_id.to_owned(), generation);
        }
    }

    pub fn disable_durable_nonce(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.disable_durable_nonce = true;
        }
    }

    pub fn fail_next_record_outcome(&self) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.fail_next_record_outcome = true;
        }
    }

    pub fn expire_sending_to_unknown(&self, key: &IntentKey, now: UtcInstant) {
        if let Ok(mut guard) = self.inner.lock() {
            if let Some(rec) = guard.records.get_mut(key) {
                if matches!(rec.state, LedgerState::Sending) {
                    rec.state = LedgerState::Unknown {
                        reason: "sending_lease_expired".to_owned(),
                        observed_at: now,
                    };
                }
            }
            if let Some(link) = guard.cancel_links.get_mut(key) {
                if link.link_state == CancelLinkState::Sending {
                    link.link_state = CancelLinkState::Sent;
                    link.lease_until = None;
                }
            }
        }
    }

    pub fn is_unknown_resolved(&self, key: &IntentKey) -> bool {
        self.inner
            .lock()
            .ok()
            .is_some_and(|g| g.resolved_unknowns.contains(key))
    }

    pub fn is_account_frozen(&self, account_id: &str) -> bool {
        self.inner
            .lock()
            .ok()
            .is_some_and(|g| account_is_frozen(&g, account_id))
    }

    pub fn claim_calls(&self) -> usize {
        self.claim_count.load(Ordering::Acquire)
    }

    pub fn seed_raw_record(&self, rec: LedgerRecord) {
        if let Ok(mut guard) = self.inner.lock() {
            let key = rec.intent_key.clone();
            guard
                .generations
                .entry(key.account_id.clone())
                .or_insert(rec.generation);
            guard.cloids_by_acct.insert(
                (key.account_id.clone(), rec.client_order_id.clone()),
                key.clone(),
            );
            guard.records.insert(key, rec);
        }
    }
}

pub(crate) fn dec_val(raw: &str) -> Result<Decimal, LedgerError> {
    Decimal::from_str_exact(raw).map_err(|_| LedgerError::new("invalid_decimal"))
}

pub(crate) fn is_pos_dec(raw: &str) -> bool {
    Decimal::from_str_exact(raw).is_ok_and(|d| d > Decimal::ZERO)
}

use crate::test_ledger_cancel::{
    account_is_frozen, is_hl_cloid, verify_production_reconcile_invariants,
};

impl OrderLedgerPort for HlTestLedger {
    async fn claim_sending(&self, request: &ClaimRequest) -> Result<ClaimDecision, LedgerError> {
        if !is_pos_dec(&request.requested_qty.value()) {
            return Err(LedgerError::new("requested_qty_must_be_positive"));
        }
        self.claim_count.fetch_add(1, Ordering::AcqRel);
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        claim_sending_locked(&mut guard, &self.next_attempt, request)
    }

    async fn record_outcome(
        &self,
        intent_key: &IntentKey,
        attempt_id: u64,
        outcome: &AttemptOutcome,
    ) -> Result<LedgerRecord, LedgerError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        if guard.fail_next_record_outcome {
            guard.fail_next_record_outcome = false;
            return Err(LedgerError::new("injected_record_outcome_failure"));
        }
        let rec = guard
            .records
            .get_mut(intent_key)
            .ok_or_else(|| LedgerError::new("missing_record"))?;
        if rec.attempt_id != attempt_id {
            return Err(LedgerError::new("attempt_id_mismatch"));
        }
        if !matches!(rec.state, LedgerState::Sending) {
            return Err(LedgerError::new("intent_already_finalized"));
        }
        let req_dec = dec_val(&rec.requested_qty.value())?;
        rec.state = match outcome {
            AttemptOutcome::NotSent {
                reason,
                observed_at,
            } => LedgerState::NotSent {
                reason: reason.clone(),
                observed_at: *observed_at,
            },
            AttemptOutcome::Accepted {
                vendor_id,
                accepted_qty,
                observed_at,
            } => {
                let acc_dec = dec_val(&accepted_qty.value())?;
                if acc_dec <= Decimal::ZERO || acc_dec > req_dec {
                    return Err(LedgerError::new("invalid_accepted_qty"));
                }
                LedgerState::Accepted {
                    vendor_id: vendor_id.clone(),
                    accepted_qty: accepted_qty.clone(),
                    observed_at: *observed_at,
                }
            }
            AttemptOutcome::Rejected {
                reason,
                observed_at,
            } => LedgerState::Rejected {
                reason: reason.clone(),
                observed_at: *observed_at,
            },
            AttemptOutcome::Unknown {
                reason,
                observed_at,
            } => LedgerState::Unknown {
                reason: reason.clone(),
                observed_at: *observed_at,
            },
        };
        let cloned = rec.clone();
        if let Some(link) = guard.cancel_links.get_mut(intent_key) {
            match outcome {
                AttemptOutcome::NotSent { .. } | AttemptOutcome::Rejected { .. } => {
                    link.link_state = CancelLinkState::VoidNotSent;
                    link.lease_until = None;
                }
                AttemptOutcome::Accepted { .. } | AttemptOutcome::Unknown { .. } => {
                    link.link_state = CancelLinkState::Sent;
                    link.lease_until = None;
                }
            }
        }
        Ok(cloned)
    }

    async fn load_record(
        &self,
        intent_key: &IntentKey,
    ) -> Result<Option<LedgerRecord>, LedgerError> {
        let guard = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        Ok(guard.records.get(intent_key).cloned())
    }

    async fn save_verified_hl_reconcile(
        &self,
        intent_key: &IntentKey,
        snapshot: &ReconcileSnapshot,
        fingerprint: &PayloadFingerprint,
    ) -> Result<LedgerRecord, LedgerError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        if guard.cancel_links.contains_key(intent_key) {
            return Err(LedgerError::new("cannot_reconcile_cancel_link"));
        }
        let existing = guard
            .records
            .get(intent_key)
            .ok_or_else(|| LedgerError::new("missing_record"))?;
        if &existing.fingerprint != fingerprint
            || existing.order_currency.as_str() != "USDC"
            || !is_hl_cloid(&existing.client_order_id)
            || snapshot.vendor_id.parse::<u64>().is_err_and(|_| true)
            || snapshot.vendor_id.parse::<u64>().is_ok_and(|v| v == 0)
            || snapshot
                .fills
                .values()
                .any(|f| f.price.currency().as_str() != "USDC")
        {
            return Err(LedgerError::new(
                "hl_recovery_ownership_or_fingerprint_mismatch",
            ));
        }
        verify_production_reconcile_invariants(existing, snapshot)?;
        let was_sending = matches!(existing.state, LedgerState::Sending);
        let was_unknown = matches!(existing.state, LedgerState::Unknown { .. });
        let rec = guard
            .records
            .get_mut(intent_key)
            .ok_or_else(|| LedgerError::new("missing_record"))?;
        if was_sending {
            rec.state = LedgerState::Accepted {
                vendor_id: snapshot.vendor_id.clone(),
                accepted_qty: snapshot.accepted_qty.clone(),
                observed_at: snapshot.last_observed_at,
            };
        }
        rec.reconciled = Some(snapshot.clone());
        let cloned = rec.clone();
        if was_unknown && snapshot.status == ReconcileStatus::Closed {
            guard.resolved_unknowns.insert(intent_key.clone());
        }
        Ok(cloned)
    }

    async fn reserve_hl_signer_nonce(
        &self,
        signer_scope_key: &str,
        candidate_ms: u64,
        _observed_at: UtcInstant,
    ) -> Result<u64, LedgerError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        if guard.disable_durable_nonce {
            return Err(LedgerError::new("hl_durable_nonce_unsupported"));
        }
        if candidate_ms == 0 {
            return Err(LedgerError::new("invalid_nonce_candidate"));
        }
        let entry = guard
            .signer_nonces
            .entry(signer_scope_key.to_owned())
            .or_insert(0);
        let next = if *entry == 0 {
            candidate_ms
        } else {
            candidate_ms.max(entry.saturating_add(1))
        };
        *entry = next;
        Ok(next)
    }

    async fn save_reconcile(
        &self,
        intent_key: &IntentKey,
        snapshot: &ReconcileSnapshot,
    ) -> Result<LedgerRecord, LedgerError> {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        if guard.cancel_links.contains_key(intent_key) {
            return Err(LedgerError::new("cannot_reconcile_cancel_link"));
        }
        let existing = guard
            .records
            .get(intent_key)
            .ok_or_else(|| LedgerError::new("missing_record"))?;
        verify_production_reconcile_invariants(existing, snapshot)?;
        let rec = guard
            .records
            .get_mut(intent_key)
            .ok_or_else(|| LedgerError::new("missing_record"))?;
        rec.reconciled = Some(snapshot.clone());
        Ok(rec.clone())
    }
}

pub(crate) fn claim_sending_locked(
    guard: &mut LedgerInner,
    next_attempt: &AtomicUsize,
    request: &ClaimRequest,
) -> Result<ClaimDecision, LedgerError> {
    let expected_gen = *guard
        .generations
        .entry(request.intent_key.account_id.clone())
        .or_insert(request.generation);
    if expected_gen != request.generation {
        return Ok(ClaimDecision::GenerationMismatch {
            expected: expected_gen,
            actual: request.generation,
        });
    }
    if let Some(existing) = guard.records.get(&request.intent_key) {
        if existing.fingerprint == request.fingerprint {
            return Ok(ClaimDecision::AlreadyClaimed(Box::new(existing.clone())));
        }
        return Ok(ClaimDecision::Conflict {
            existing_fingerprint: existing.fingerprint.clone(),
        });
    }
    if account_is_frozen(guard, &request.intent_key.account_id) {
        return Err(LedgerError::new("account_frozen_unknown_or_sending"));
    }
    let cloid_key = (
        request.intent_key.account_id.clone(),
        request.client_order_id.clone(),
    );
    if let Some(owner) = guard.cloids_by_acct.get(&cloid_key) {
        if owner != &request.intent_key {
            return Err(LedgerError::new("duplicate_cloid_on_account"));
        }
    }
    let attempt_id = u64::try_from(next_attempt.fetch_add(1, Ordering::AcqRel))
        .map_err(|_| LedgerError::new("attempt_overflow"))?;
    let rec = LedgerRecord {
        intent_key: request.intent_key.clone(),
        fingerprint: request.fingerprint.clone(),
        client_order_id: request.client_order_id.clone(),
        requested_qty: request.requested_qty.clone(),
        order_currency: request.order_currency.clone(),
        generation: request.generation,
        attempt_id,
        state: LedgerState::Sending,
        reconciled: None,
    };
    guard
        .cloids_by_acct
        .insert(cloid_key, request.intent_key.clone());
    guard.records.insert(request.intent_key.clone(), rec);
    Ok(ClaimDecision::Claimed { attempt_id })
}
