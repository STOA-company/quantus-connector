use std::{collections::BTreeMap, future::Future, sync::Mutex};

use qb_types::{time::UtcInstant, Currency, Qty};
use quantus_connector::{
    AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerError, LedgerRecord, LedgerState,
    OrderLedgerPort, OrderSide, PayloadFingerprint, ReconcileSnapshot,
};

#[derive(Default)]
struct Inner {
    records: BTreeMap<IntentKey, LedgerRecord>,
    save_calls: usize,
    fail_next_save: Option<String>,
}

#[derive(Default)]
pub(crate) struct InMemoryReconcileLedger {
    inner: Mutex<Inner>,
}

impl InMemoryReconcileLedger {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn seed_accepted(
        &self,
        key: &IntentKey,
        vendor_id: &str,
        qty: &str,
        currency: &str,
        observed_at: UtcInstant,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let fp = PayloadFingerprint::parse_hex("a".repeat(64))?;
        let parsed_qty = Qty::parse(qty)?;
        let record = LedgerRecord {
            intent_key: key.clone(),
            fingerprint: fp,
            client_order_id: key.client_order_id(),
            requested_qty: parsed_qty.clone(),
            order_currency: Currency::new(currency)?,
            generation: 1,
            attempt_id: 1,
            state: LedgerState::Accepted {
                vendor_id: vendor_id.to_owned(),
                accepted_qty: parsed_qty,
                observed_at,
            },
            reconciled: None,
        };
        if let Ok(mut g) = self.inner.lock() {
            g.records.insert(key.clone(), record);
        }
        Ok(())
    }

    pub(crate) fn save_calls(&self) -> usize {
        self.inner.lock().map(|g| g.save_calls).unwrap_or(0)
    }

    pub(crate) fn inject_next_save_failure(&self, reason: &str) {
        if let Ok(mut g) = self.inner.lock() {
            g.fail_next_save = Some(reason.to_owned());
        }
    }

    pub(crate) fn reconciled(&self, key: &IntentKey) -> Option<ReconcileSnapshot> {
        self.inner
            .lock()
            .ok()
            .and_then(|g| g.records.get(key).and_then(|r| r.reconciled.clone()))
    }
}

pub(crate) fn intent_key(symbol: &str, leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: "round-dbfi-rec-20261122".to_owned(),
        account_id: "acct-dbfi-rec-01".to_owned(),
        strategy_run_id: "strat-dbfi-rec".to_owned(),
        instrument_id: symbol.to_owned(),
        side: OrderSide::Buy,
        leg_seq,
    }
}

impl OrderLedgerPort for InMemoryReconcileLedger {
    async fn claim_sending(&self, _request: &ClaimRequest) -> Result<ClaimDecision, LedgerError> {
        Err(LedgerError::new("read_only_reconcile_ledger"))
    }

    async fn record_outcome(
        &self,
        _intent_key: &IntentKey,
        _attempt_id: u64,
        _outcome: &AttemptOutcome,
    ) -> Result<LedgerRecord, LedgerError> {
        Err(LedgerError::new("read_only_reconcile_ledger"))
    }

    fn load_record<'a>(
        &'a self,
        intent_key: &'a IntentKey,
    ) -> impl Future<Output = Result<Option<LedgerRecord>, LedgerError>> + Send + 'a {
        let res = (|| {
            let g = self
                .inner
                .lock()
                .map_err(|_| LedgerError::new("lock_poisoned"))?;
            Ok(g.records.get(intent_key).cloned())
        })();
        async move { res }
    }

    fn save_reconcile<'a>(
        &'a self,
        intent_key: &'a IntentKey,
        snapshot: &'a ReconcileSnapshot,
    ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
        let res = (|| {
            let mut g = self
                .inner
                .lock()
                .map_err(|_| LedgerError::new("lock_poisoned"))?;
            g.save_calls += 1;
            if let Some(reason) = g.fail_next_save.take() {
                return Err(LedgerError::new(reason));
            }
            let rec = g
                .records
                .get_mut(intent_key)
                .ok_or_else(|| LedgerError::new("intent_not_found"))?;
            if rec.intent_key.account_id != snapshot.account_id {
                return Err(LedgerError::new("account_mismatch"));
            }
            rec.reconciled = Some(snapshot.clone());
            Ok(rec.clone())
        })();
        async move { res }
    }
}
