//! Minimal in-memory order ledger shared by the three venues.
use std::{collections::BTreeMap, sync::Mutex};

use quantus_connector::{
    AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerError, LedgerRecord, LedgerState,
    OrderLedgerPort, ReconcileSnapshot,
};

#[derive(Default)]
pub struct MemoryLedger(Mutex<BTreeMap<IntentKey, LedgerRecord>>);

impl MemoryLedger {
    fn with<T>(
        &self,
        run: impl FnOnce(&mut BTreeMap<IntentKey, LedgerRecord>) -> Result<T, LedgerError>,
    ) -> Result<T, LedgerError> {
        let mut records = self.0.lock().map_err(|_| LedgerError::new("lock"))?;
        run(&mut records)
    }

    fn update(
        &self,
        key: &IntentKey,
        change: impl FnOnce(&mut LedgerRecord),
    ) -> Result<LedgerRecord, LedgerError> {
        self.with(|records| {
            let record = records
                .get_mut(key)
                .ok_or_else(|| LedgerError::new("missing"))?;
            change(record);
            Ok(record.clone())
        })
    }

    pub fn client_order_ids(&self) -> Result<Vec<String>, LedgerError> {
        self.with(|records| {
            Ok(records
                .values()
                .map(|record| record.client_order_id.clone())
                .collect())
        })
    }
}

impl OrderLedgerPort for MemoryLedger {
    async fn claim_sending(&self, request: &ClaimRequest) -> Result<ClaimDecision, LedgerError> {
        self.with(|records| {
            if let Some(existing) = records.get(&request.intent_key) {
                return Ok(ClaimDecision::AlreadyClaimed(Box::new(existing.clone())));
            }
            records.insert(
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
        })
    }

    async fn record_outcome(
        &self,
        intent_key: &IntentKey,
        _attempt_id: u64,
        outcome: &AttemptOutcome,
    ) -> Result<LedgerRecord, LedgerError> {
        let AttemptOutcome::Accepted {
            vendor_id,
            accepted_qty,
            observed_at,
        } = outcome
        else {
            return Err(LedgerError::new("mock order was not accepted"));
        };
        self.update(intent_key, |record| {
            record.state = LedgerState::Accepted {
                vendor_id: vendor_id.clone(),
                accepted_qty: accepted_qty.clone(),
                observed_at: *observed_at,
            };
        })
    }

    async fn load_record(
        &self,
        intent_key: &IntentKey,
    ) -> Result<Option<LedgerRecord>, LedgerError> {
        self.with(|records| Ok(records.get(intent_key).cloned()))
    }

    async fn save_reconcile(
        &self,
        intent_key: &IntentKey,
        snapshot: &ReconcileSnapshot,
    ) -> Result<LedgerRecord, LedgerError> {
        self.update(intent_key, |record| {
            record.reconciled = Some(snapshot.clone());
        })
    }
}
