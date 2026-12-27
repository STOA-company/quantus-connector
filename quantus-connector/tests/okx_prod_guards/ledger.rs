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
pub struct CountingLedger {
    records: Mutex<BTreeMap<IntentKey, LedgerRecord>>,
    claims: AtomicUsize,
}

impl CountingLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn claim_calls(&self) -> usize {
        self.claims.load(Ordering::Acquire)
    }
}

impl OrderLedgerPort for CountingLedger {
    fn claim_sending<'a>(
        &'a self,
        request: &'a ClaimRequest,
    ) -> impl Future<Output = Result<ClaimDecision, LedgerError>> + Send + 'a {
        self.claims.fetch_add(1, Ordering::AcqRel);
        let res = (|| {
            let mut guard = self
                .records
                .lock()
                .map_err(|_| LedgerError::new("lock_poisoned"))?;
            if let Some(existing) = guard.get(&request.intent_key) {
                if existing.fingerprint != request.fingerprint {
                    return Ok(ClaimDecision::Conflict {
                        existing_fingerprint: existing.fingerprint.clone(),
                    });
                }
                return Ok(ClaimDecision::AlreadyClaimed(Box::new(existing.clone())));
            }
            let attempt_id = u64::try_from(guard.len() + 1).unwrap_or(1);
            guard.insert(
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
        async move { res }
    }

    fn record_outcome<'a>(
        &'a self,
        intent_key: &'a IntentKey,
        _attempt_id: u64,
        outcome: &'a AttemptOutcome,
    ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
        let res = (|| {
            let mut guard = self
                .records
                .lock()
                .map_err(|_| LedgerError::new("lock_poisoned"))?;
            let rec = guard
                .get_mut(intent_key)
                .ok_or_else(|| LedgerError::new("missing"))?;
            rec.state = match outcome {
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
                AttemptOutcome::NotSent {
                    reason,
                    observed_at,
                } => LedgerState::NotSent {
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
        async move { res }
    }

    fn load_record<'a>(
        &'a self,
        intent_key: &'a IntentKey,
    ) -> impl Future<Output = Result<Option<LedgerRecord>, LedgerError>> + Send + 'a {
        let res = self
            .records
            .lock()
            .map(|g| g.get(intent_key).cloned())
            .map_err(|_| LedgerError::new("lock_poisoned"));
        async move { res }
    }

    fn save_reconcile<'a>(
        &'a self,
        intent_key: &'a IntentKey,
        snapshot: &'a ReconcileSnapshot,
    ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
        let res = (|| {
            let mut guard = self
                .records
                .lock()
                .map_err(|_| LedgerError::new("lock_poisoned"))?;
            let rec = guard
                .get_mut(intent_key)
                .ok_or_else(|| LedgerError::new("missing"))?;
            rec.reconciled = Some(snapshot.clone());
            Ok(rec.clone())
        })();
        async move { res }
    }
}
