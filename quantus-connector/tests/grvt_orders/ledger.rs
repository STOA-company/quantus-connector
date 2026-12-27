use std::{
    collections::BTreeMap,
    future::Future,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Mutex,
    },
};

use quantus_connector::{
    AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerError, LedgerRecord, LedgerState,
    OrderLedgerPort, ReconcileSnapshot,
};

#[derive(Default)]
struct LedgerInner {
    records: BTreeMap<IntentKey, LedgerRecord>,
    next_attempt_id: u64,
    fail_next_record_outcome: Option<String>,
}

#[derive(Default)]
pub struct OrderTestLedger {
    claims: AtomicUsize,
    inner: Mutex<LedgerInner>,
}

impl OrderTestLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn claim_count(&self) -> usize {
        self.claims.load(Ordering::Acquire)
    }

    pub fn fail_next_record_outcome(&self, reason: &str) {
        if let Ok(mut g) = self.inner.lock() {
            g.fail_next_record_outcome = Some(reason.to_owned());
        }
    }

    pub fn record(&self, key: &IntentKey) -> Option<LedgerRecord> {
        self.inner
            .lock()
            .ok()
            .and_then(|g| g.records.get(key).cloned())
    }

    pub fn seed_record(&self, record: LedgerRecord) {
        if let Ok(mut g) = self.inner.lock() {
            g.records.insert(record.intent_key.clone(), record);
        }
    }
}

impl OrderLedgerPort for OrderTestLedger {
    fn claim_sending<'a>(
        &'a self,
        request: &'a ClaimRequest,
    ) -> impl Future<Output = Result<ClaimDecision, LedgerError>> + Send + 'a {
        self.claims.fetch_add(1, Ordering::AcqRel);
        let out = (|| {
            let mut g = self
                .inner
                .lock()
                .map_err(|_| LedgerError::new("lock_poisoned"))?;
            if let Some(existing) = g.records.get(&request.intent_key) {
                if existing.fingerprint != request.fingerprint {
                    return Ok(ClaimDecision::Conflict {
                        existing_fingerprint: existing.fingerprint.clone(),
                    });
                }
                return Ok(ClaimDecision::AlreadyClaimed(Box::new(existing.clone())));
            }
            g.next_attempt_id += 1;
            let attempt_id = g.next_attempt_id;
            g.records.insert(
                request.intent_key.clone(),
                LedgerRecord {
                    intent_key: request.intent_key.clone(),
                    fingerprint: request.fingerprint.clone(),
                    client_order_id: request.client_order_id.clone(),
                    requested_qty: request.requested_qty.clone(),
                    order_currency: request.order_currency.clone(),
                    generation: request.generation,
                    attempt_id,
                    state: LedgerState::Sending,
                    reconciled: None,
                },
            );
            Ok(ClaimDecision::Claimed { attempt_id })
        })();
        async move { out }
    }

    fn record_outcome<'a>(
        &'a self,
        intent_key: &'a IntentKey,
        attempt_id: u64,
        outcome: &'a AttemptOutcome,
    ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
        let out = (|| {
            let mut g = self
                .inner
                .lock()
                .map_err(|_| LedgerError::new("lock_poisoned"))?;
            if let Some(reason) = g.fail_next_record_outcome.take() {
                return Err(LedgerError::new(reason));
            }
            let rec = g
                .records
                .get_mut(intent_key)
                .ok_or_else(|| LedgerError::new("not_found"))?;
            if rec.attempt_id != attempt_id {
                return Err(LedgerError::new("attempt_mismatch"));
            }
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
                } => LedgerState::Accepted {
                    vendor_id: vendor_id.clone(),
                    accepted_qty: accepted_qty.clone(),
                    observed_at: *observed_at,
                },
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
            Ok(rec.clone())
        })();
        async move { out }
    }

    fn load_record<'a>(
        &'a self,
        intent_key: &'a IntentKey,
    ) -> impl Future<Output = Result<Option<LedgerRecord>, LedgerError>> + Send + 'a {
        let out = self
            .inner
            .lock()
            .map(|g| g.records.get(intent_key).cloned())
            .map_err(|_| LedgerError::new("lock_poisoned"));
        async move { out }
    }

    fn save_reconcile<'a>(
        &'a self,
        intent_key: &'a IntentKey,
        snapshot: &'a ReconcileSnapshot,
    ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
        let out = (|| {
            let mut g = self
                .inner
                .lock()
                .map_err(|_| LedgerError::new("lock_poisoned"))?;
            let rec = g
                .records
                .get_mut(intent_key)
                .ok_or_else(|| LedgerError::new("not_found"))?;
            rec.reconciled = Some(snapshot.clone());
            Ok(rec.clone())
        })();
        async move { out }
    }
}
