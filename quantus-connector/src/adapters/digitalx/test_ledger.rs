//! Minimal faithful in-memory `OrderLedgerPort` for offline adapter tests.
#[cfg(test)]
pub(crate) mod inner {
    use std::{collections::BTreeMap, future::Future, sync::Mutex};

    use crate::{
        order::{
            AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerError, LedgerRecord,
            LedgerState, OrderLedgerPort,
        },
        reconcile::ReconcileSnapshot,
    };

    #[derive(Default)]
    pub(crate) struct MemLedger {
        generation: u64,
        next_attempt: Mutex<u64>,
        records: Mutex<BTreeMap<IntentKey, LedgerRecord>>,
    }

    impl MemLedger {
        pub(crate) fn new(generation: u64) -> Self {
            Self {
                generation,
                next_attempt: Mutex::new(1),
                records: Mutex::new(BTreeMap::new()),
            }
        }
    }

    impl OrderLedgerPort for MemLedger {
        fn claim_sending<'a>(
            &'a self,
            request: &'a ClaimRequest,
        ) -> impl Future<Output = Result<ClaimDecision, LedgerError>> + Send + 'a {
            let result = (|| {
                if request.generation != self.generation {
                    return Ok(ClaimDecision::GenerationMismatch {
                        expected: self.generation,
                        actual: request.generation,
                    });
                }
                let mut map = self
                    .records
                    .lock()
                    .map_err(|_| LedgerError::new("lock_poisoned"))?;
                if let Some(existing) = map.get(&request.intent_key) {
                    return if existing.fingerprint == request.fingerprint {
                        Ok(ClaimDecision::AlreadyClaimed(Box::new(existing.clone())))
                    } else {
                        Ok(ClaimDecision::Conflict {
                            existing_fingerprint: existing.fingerprint.clone(),
                        })
                    };
                }
                let mut seq = self
                    .next_attempt
                    .lock()
                    .map_err(|_| LedgerError::new("lock_poisoned"))?;
                let attempt_id = *seq;
                *seq = seq.saturating_add(1);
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
                map.insert(request.intent_key.clone(), rec);
                Ok(ClaimDecision::Claimed { attempt_id })
            })();
            std::future::ready(result)
        }

        fn record_outcome<'a>(
            &'a self,
            intent_key: &'a IntentKey,
            attempt_id: u64,
            outcome: &'a AttemptOutcome,
        ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
            let result = (|| {
                let mut map = self
                    .records
                    .lock()
                    .map_err(|_| LedgerError::new("lock_poisoned"))?;
                let rec = map
                    .get_mut(intent_key)
                    .ok_or_else(|| LedgerError::new("missing_record"))?;
                if rec.attempt_id != attempt_id {
                    return Err(LedgerError::new("attempt_id_mismatch"));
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
            std::future::ready(result)
        }

        fn load_record<'a>(
            &'a self,
            intent_key: &'a IntentKey,
        ) -> impl Future<Output = Result<Option<LedgerRecord>, LedgerError>> + Send + 'a {
            let result = self
                .records
                .lock()
                .map(|m| m.get(intent_key).cloned())
                .map_err(|_| LedgerError::new("lock_poisoned"));
            std::future::ready(result)
        }

        fn save_reconcile<'a>(
            &'a self,
            intent_key: &'a IntentKey,
            snapshot: &'a ReconcileSnapshot,
        ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
            let result = (|| {
                let mut map = self
                    .records
                    .lock()
                    .map_err(|_| LedgerError::new("lock_poisoned"))?;
                let rec = map
                    .get_mut(intent_key)
                    .ok_or_else(|| LedgerError::new("missing_record"))?;
                if rec.intent_key.account_id != snapshot.account_id {
                    return Err(LedgerError::new("account_mismatch"));
                }
                rec.reconciled = Some(snapshot.clone());
                Ok(rec.clone())
            })();
            std::future::ready(result)
        }
    }

    pub(crate) struct FailOnceClaimLedger {
        fail_remaining: std::sync::atomic::AtomicUsize,
        pub(crate) claim_calls: std::sync::atomic::AtomicUsize,
        pub(crate) inner: MemLedger,
    }

    impl FailOnceClaimLedger {
        pub(crate) fn new(generation: u64) -> Self {
            Self {
                fail_remaining: std::sync::atomic::AtomicUsize::new(1),
                claim_calls: std::sync::atomic::AtomicUsize::new(0),
                inner: MemLedger::new(generation),
            }
        }
    }

    impl OrderLedgerPort for FailOnceClaimLedger {
        fn claim_sending<'a>(
            &'a self,
            request: &'a ClaimRequest,
        ) -> impl Future<Output = Result<ClaimDecision, LedgerError>> + Send + 'a {
            let calls = self
                .claim_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let fail = calls == 0
                && self
                    .fail_remaining
                    .swap(0, std::sync::atomic::Ordering::SeqCst)
                    > 0;
            async move {
                if fail {
                    return Err(LedgerError::new("transient_claim_outage"));
                }
                self.inner.claim_sending(request).await
            }
        }

        fn record_outcome<'a>(
            &'a self,
            intent_key: &'a IntentKey,
            attempt_id: u64,
            outcome: &'a AttemptOutcome,
        ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
            self.inner.record_outcome(intent_key, attempt_id, outcome)
        }

        fn load_record<'a>(
            &'a self,
            intent_key: &'a IntentKey,
        ) -> impl Future<Output = Result<Option<LedgerRecord>, LedgerError>> + Send + 'a {
            self.inner.load_record(intent_key)
        }

        fn save_reconcile<'a>(
            &'a self,
            intent_key: &'a IntentKey,
            snapshot: &'a ReconcileSnapshot,
        ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
            self.inner.save_reconcile(intent_key, snapshot)
        }
    }
}
