//! Shared in-memory ledger enforcing account and order invariants across broker tests.
#[path = "pg_faithful_cancel.rs"]
mod cancel;
#[path = "pg_faithful_expiry.rs"]
mod expiry;
#[path = "pg_faithful_reconcile.rs"]
mod reconcile;
#[path = "pg_faithful_rules.rs"]
mod rules;

use std::{collections::BTreeMap, future::Future, sync::Mutex};

use qb_types::time::UtcInstant;
use quantus_connector::{
    AttemptOutcome, CancelLinkState, ClaimDecision, ClaimRequest, IntentKey, LedgerError,
    LedgerRecord, LedgerState, OrderLedgerPort, ReconcileSnapshot, ReconcileStatus,
};

pub use self::{
    reconcile::{ERR_ACCOUNT_MISMATCH, ERR_INVALID_STATE_TRANSITION, ERR_RECONCILE_CONFLICT},
    rules::ERR_ACCEPTED_EXCEEDS_REQUESTED,
};

pub const ERR_ACCOUNT_FROZEN_UNKNOWN: &str = "account_frozen_unknown";
pub const ERR_ACCOUNT_GENERATION_MISSING: &str = "account_generation_missing";
pub const ERR_GENERATION_REGRESSED: &str = "generation_regressed";
pub const ERR_INTENT_NOT_FOUND: &str = "intent_not_found";
pub const ERR_ATTEMPT_MISMATCH: &str = "attempt_id_mismatch";
pub const ERR_INVALID_UNKNOWN_RESOLUTION: &str = "invalid_unknown_resolution";

#[derive(Default)]
struct LedgerInner {
    records: BTreeMap<IntentKey, LedgerRecord>,
    links: BTreeMap<IntentKey, quantus_connector::CancelLinkRecord>,
    claimed_at: BTreeMap<IntentKey, UtcInstant>,
    account_generations: BTreeMap<String, u64>,
    resolved_unknowns: BTreeMap<IntentKey, String>,
    claim_calls: usize,
    save_reconcile_calls: usize,
    fail_next_claim: Option<String>,
    fail_next_record_outcome: Option<String>,
    fail_next_save_reconcile: Option<String>,
}

/// Shared PG16-faithful `OrderLedgerPort` implementation for adapter integration tests.
#[derive(Default)]
pub struct PgFaithfulTestLedger {
    inner: Mutex<LedgerInner>,
}

impl PgFaithfulTestLedger {
    /// Creates a PG16-faithful test ledger requiring explicit `set_account_generation` before claims.
    pub fn new() -> Self {
        Self::default()
    }

    /// Initializes or monotonically advances an account's dispatch generation fence.
    pub fn set_account_generation(
        &self,
        account_id: &str,
        generation: u64,
    ) -> Result<u64, LedgerError> {
        if !reconcile::is_clean_nonempty(account_id) || i64::try_from(generation).is_err() {
            return Err(LedgerError::new("invalid_account_generation"));
        }
        let mut guard = self.lock()?;
        if let Some(&current) = guard.account_generations.get(account_id) {
            if generation < current {
                return Err(LedgerError::new(ERR_GENERATION_REGRESSED));
            }
        }
        guard
            .account_generations
            .insert(account_id.to_owned(), generation);
        Ok(generation)
    }

    pub fn inject_fail_next_claim(&self, reason: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.fail_next_claim = Some(reason.to_owned());
        }
    }

    pub fn inject_fail_next_record_outcome(&self, reason: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.fail_next_record_outcome = Some(reason.to_owned());
        }
    }

    pub fn inject_fail_next_save_reconcile(&self, reason: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.fail_next_save_reconcile = Some(reason.to_owned());
        }
    }

    pub fn record_for(&self, key: &IntentKey) -> Option<LedgerRecord> {
        self.inner
            .lock()
            .ok()
            .and_then(|guard| guard.records.get(key).cloned())
    }

    pub fn claim_calls(&self) -> usize {
        self.inner.lock().map(|g| g.claim_calls).unwrap_or(0)
    }

    pub fn save_reconcile_calls(&self) -> usize {
        self.inner
            .lock()
            .map(|g| g.save_reconcile_calls)
            .unwrap_or(0)
    }

    /// Seeds an already-accepted intent record with PG-compliant identity and positive quantity.
    pub fn seed_accepted(
        &self,
        key: &IntentKey,
        vendor_id: &str,
        qty: &str,
        currency: &str,
        observed_at: UtcInstant,
    ) -> Result<LedgerRecord, LedgerError> {
        let mut guard = self.lock()?;
        if guard.records.contains_key(key) {
            return Err(LedgerError::new("intent_already_exists"));
        }
        let generation = guard
            .account_generations
            .get(&key.account_id)
            .copied()
            .unwrap_or(1);
        let record =
            rules::build_seeded_accepted(key, vendor_id, qty, currency, generation, observed_at)?;
        guard
            .account_generations
            .entry(key.account_id.clone())
            .or_insert(generation);
        guard.records.insert(key.clone(), record.clone());
        Ok(record)
    }

    /// Records a write-once resolution for an `Unknown` intent so its frozen account can resume.
    pub fn resolve_unknown(
        &self,
        key: &IntentKey,
        resolution_kind: &str,
    ) -> Result<(), LedgerError> {
        reconcile::validate_intent_key(key)?;
        if !matches!(
            resolution_kind,
            "confirmed_not_sent" | "confirmed_rejected" | "reconciled_closed"
        ) {
            return Err(LedgerError::new(ERR_INVALID_UNKNOWN_RESOLUTION));
        }
        let mut guard = self.lock()?;
        let existing = guard
            .records
            .get(key)
            .ok_or_else(|| LedgerError::new(ERR_INTENT_NOT_FOUND))?;
        if !matches!(existing.state, LedgerState::Unknown { .. }) {
            return Err(LedgerError::new(ERR_INVALID_STATE_TRANSITION));
        }
        if resolution_kind == "reconciled_closed"
            && existing
                .reconciled
                .as_ref()
                .is_none_or(|snap| snap.status != ReconcileStatus::Closed)
        {
            return Err(LedgerError::new(ERR_INVALID_STATE_TRANSITION));
        }
        if guard.resolved_unknowns.contains_key(key) {
            return Err(LedgerError::new(ERR_INVALID_STATE_TRANSITION));
        }
        cancel::void_on_resolution(&mut guard, key, resolution_kind)?;
        guard
            .resolved_unknowns
            .insert(key.clone(), resolution_kind.to_owned());
        Ok(())
    }

    pub fn unresolved_unknown_count(&self, account_id: &str) -> usize {
        self.inner
            .lock()
            .map(|guard| count_unresolved_unknowns(&guard, account_id))
            .unwrap_or(0)
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, LedgerInner>, LedgerError> {
        self.inner
            .lock()
            .map_err(|_| LedgerError::new("ledger_lock_poisoned"))
    }
}

fn count_unresolved_unknowns(guard: &LedgerInner, account_id: &str) -> usize {
    guard
        .records
        .iter()
        .filter(|(key, rec)| {
            key.account_id == account_id
                && matches!(rec.state, LedgerState::Unknown { .. })
                && !guard.resolved_unknowns.contains_key(*key)
                && !guard.links.get(*key).is_some_and(|link| {
                    matches!(
                        link.link_state,
                        CancelLinkState::Consumed
                            | CancelLinkState::SupersededParentClosed
                            | CancelLinkState::VoidNotSent
                    )
                })
        })
        .count()
}

impl OrderLedgerPort for PgFaithfulTestLedger {
    async fn nh_kr_linked_ids(
        &self,
        key: &IntentKey,
        _observed: qb_types::time::UtcInstant,
    ) -> Result<Vec<String>, LedgerError> {
        Ok(self
            .lock()?
            .records
            .values()
            .filter_map(|record| {
                if record.intent_key.account_id != key.account_id || &record.intent_key == key {
                    return None;
                }
                if let LedgerState::Accepted { vendor_id, .. } = &record.state {
                    Some(vendor_id.clone())
                } else {
                    record.reconciled.as_ref().map(|s| s.vendor_id.clone())
                }
            })
            .collect())
    }

    fn claim_sending<'a>(
        &'a self,
        request: &'a ClaimRequest,
    ) -> impl Future<Output = Result<ClaimDecision, LedgerError>> + Send + 'a {
        let decision = (|| {
            let mut guard = self.lock()?;
            guard.claim_calls += 1;
            if let Some(reason) = guard.fail_next_claim.take() {
                return Err(LedgerError::new(reason));
            }
            rules::validate_claim_request(request)?;
            let account_id = &request.intent_key.account_id;
            let Some(&expected) = guard.account_generations.get(account_id) else {
                return Err(LedgerError::new(ERR_ACCOUNT_GENERATION_MISSING));
            };
            if expected != request.generation {
                return Ok(ClaimDecision::GenerationMismatch {
                    expected,
                    actual: request.generation,
                });
            }
            expiry::expire_account(&mut guard, account_id, request.claimed_at);
            if let Some(existing) = guard.records.get(&request.intent_key) {
                if existing.fingerprint != request.fingerprint {
                    return Ok(ClaimDecision::Conflict {
                        existing_fingerprint: existing.fingerprint.clone(),
                    });
                }
                return Ok(ClaimDecision::AlreadyClaimed(Box::new(existing.clone())));
            }
            if count_unresolved_unknowns(&guard, account_id) > 0
                || guard.records.values().any(|record| {
                    record.intent_key.account_id == *account_id
                        && matches!(record.state, LedgerState::Sending)
                })
            {
                return Err(LedgerError::new(ERR_ACCOUNT_FROZEN_UNKNOWN));
            }
            if guard
                .records
                .values()
                .any(|rec| rec.client_order_id == request.client_order_id)
            {
                return Err(LedgerError::new("duplicate_client_order_id"));
            }
            guard
                .claimed_at
                .insert(request.intent_key.clone(), request.claimed_at);
            guard.records.insert(
                request.intent_key.clone(),
                LedgerRecord {
                    intent_key: request.intent_key.clone(),
                    fingerprint: request.fingerprint.clone(),
                    client_order_id: request.client_order_id.clone(),
                    requested_qty: request.requested_qty.clone(),
                    order_currency: request.order_currency.clone(),
                    generation: request.generation,
                    attempt_id: 1,
                    state: LedgerState::Sending,
                    reconciled: None,
                },
            );
            Ok(ClaimDecision::Claimed { attempt_id: 1 })
        })();
        async move { decision }
    }

    fn record_outcome<'a>(
        &'a self,
        intent_key: &'a IntentKey,
        attempt_id: u64,
        outcome: &'a AttemptOutcome,
    ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
        let result = (|| {
            let mut guard = self.lock()?;
            if let Some(reason) = guard.fail_next_record_outcome.take() {
                return Err(LedgerError::new(reason));
            }
            reconcile::validate_intent_key(intent_key)?;
            let record = guard
                .records
                .get_mut(intent_key)
                .ok_or_else(|| LedgerError::new(ERR_INTENT_NOT_FOUND))?;
            if record.attempt_id != attempt_id {
                return Err(LedgerError::new(ERR_ATTEMPT_MISMATCH));
            }
            if !matches!(record.state, LedgerState::Sending) {
                return Err(LedgerError::new(ERR_INVALID_STATE_TRANSITION));
            }
            record.state = rules::outcome_to_state(&record.requested_qty, outcome)?;
            let result = record.clone();
            cancel::finalize_outcome(&mut guard, intent_key, outcome);
            Ok(result)
        })();
        async move { result }
    }

    fn load_record<'a>(
        &'a self,
        intent_key: &'a IntentKey,
    ) -> impl Future<Output = Result<Option<LedgerRecord>, LedgerError>> + Send + 'a {
        let result = (|| {
            reconcile::validate_intent_key(intent_key)?;
            let guard = self.lock()?;
            Ok(guard.records.get(intent_key).cloned())
        })();
        async move { result }
    }

    fn save_reconcile<'a>(
        &'a self,
        intent_key: &'a IntentKey,
        snapshot: &'a ReconcileSnapshot,
    ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
        let result = (|| {
            let mut guard = self.lock()?;
            guard.save_reconcile_calls += 1;
            if let Some(reason) = guard.fail_next_save_reconcile.take() {
                return Err(LedgerError::new(reason));
            }
            if guard.links.contains_key(intent_key) {
                return Err(LedgerError::new("forbid_reconcile_on_cancel_link"));
            }
            let record = guard
                .records
                .get_mut(intent_key)
                .ok_or_else(|| LedgerError::new(ERR_INTENT_NOT_FOUND))?;
            let validated = reconcile::build_validated_reconcile(record, intent_key, snapshot)?;
            record.reconciled = Some(validated);
            Ok(record.clone())
        })();
        async move { result }
    }
}
