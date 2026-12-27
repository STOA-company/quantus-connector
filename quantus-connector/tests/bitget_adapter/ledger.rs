//! In-memory thread-safe `OrderLedgerPort` + `CancelLedgerPort` for offline Bitget write tests.
use std::{collections::BTreeMap, sync::Mutex};

use qb_types::{time::UtcInstant, Qty};
use quantus_connector::{
    AttemptOutcome, CancelClaimRequest, CancelLedgerPort, CancelLinkRecord, CancelLinkState,
    ClaimDecision, ClaimRequest, IntentKey, LedgerError, LedgerRecord, LedgerState,
    MarkCancelSentRequest, OrderLedgerPort, ReconcileSnapshot,
};

#[derive(Default)]
struct State {
    next_attempt: u64,
    records: BTreeMap<String, LedgerRecord>,
    cancels: BTreeMap<String, CancelLinkRecord>,
}

#[derive(Default)]
pub struct TestBitgetLedger {
    inner: Mutex<State>,
}

fn key_id(key: &IntentKey) -> String {
    format!(
        "{}|{}|{}|{}|{}",
        key.round_id, key.account_id, key.strategy_run_id, key.instrument_id, key.leg_seq
    )
}

impl TestBitgetLedger {
    pub fn cancel_link(&self, cancel_key: &IntentKey) -> Option<CancelLinkRecord> {
        self.inner
            .lock()
            .ok()
            .and_then(|s| s.cancels.get(&key_id(cancel_key)).cloned())
    }

    pub fn record(&self, intent_key: &IntentKey) -> Option<LedgerRecord> {
        self.inner
            .lock()
            .ok()
            .and_then(|s| s.records.get(&key_id(intent_key)).cloned())
    }

    pub fn insert_accepted(
        &self,
        intent_key: IntentKey,
        client_order_id: &str,
        vendor_id: &str,
        requested_qty: &str,
        currency: &str,
        observed_at: UtcInstant,
    ) -> Result<LedgerRecord, Box<dyn std::error::Error>> {
        let qty = Qty::parse(requested_qty)?;
        let ccy = qb_types::Currency::new(currency)?;
        let fp = quantus_connector::PayloadFingerprint::parse_hex("a".repeat(64))
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let rec = LedgerRecord {
            intent_key: intent_key.clone(),
            fingerprint: fp,
            client_order_id: client_order_id.to_owned(),
            requested_qty: qty.clone(),
            order_currency: ccy,
            generation: 1,
            attempt_id: 1,
            state: LedgerState::Accepted {
                vendor_id: vendor_id.to_owned(),
                accepted_qty: qty,
                observed_at,
            },
            reconciled: None,
        };
        let mut st = self
            .inner
            .lock()
            .map_err(|_| std::io::Error::other("ledger lock poisoned"))?;
        st.records.insert(key_id(&intent_key), rec.clone());
        Ok(rec)
    }

    fn claim_inner(&self, req: &ClaimRequest) -> Result<ClaimDecision, LedgerError> {
        let mut st = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        let k = key_id(&req.intent_key);
        if let Some(existing) = st.records.get(&k) {
            if existing.fingerprint != req.fingerprint {
                return Ok(ClaimDecision::Conflict {
                    existing_fingerprint: existing.fingerprint.clone(),
                });
            }
            if existing.generation != req.generation {
                return Ok(ClaimDecision::GenerationMismatch {
                    expected: existing.generation,
                    actual: req.generation,
                });
            }
            return Ok(ClaimDecision::AlreadyClaimed(Box::new(existing.clone())));
        }
        st.next_attempt = st.next_attempt.saturating_add(1);
        let attempt_id = st.next_attempt;
        let rec = LedgerRecord {
            intent_key: req.intent_key.clone(),
            fingerprint: req.fingerprint.clone(),
            client_order_id: req.client_order_id.clone(),
            requested_qty: req.requested_qty.clone(),
            order_currency: req.order_currency.clone(),
            generation: req.generation,
            attempt_id,
            state: LedgerState::Sending,
            reconciled: None,
        };
        st.records.insert(k, rec);
        Ok(ClaimDecision::Claimed { attempt_id })
    }
}

impl OrderLedgerPort for TestBitgetLedger {
    async fn claim_sending(&self, request: &ClaimRequest) -> Result<ClaimDecision, LedgerError> {
        self.claim_inner(request)
    }

    async fn record_outcome(
        &self,
        intent_key: &IntentKey,
        attempt_id: u64,
        outcome: &AttemptOutcome,
    ) -> Result<LedgerRecord, LedgerError> {
        let mut st = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        let k = key_id(intent_key);
        let rec = st
            .records
            .get_mut(&k)
            .ok_or_else(|| LedgerError::new("missing_record"))?;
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
    }

    async fn load_record(
        &self,
        intent_key: &IntentKey,
    ) -> Result<Option<LedgerRecord>, LedgerError> {
        let st = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        Ok(st.records.get(&key_id(intent_key)).cloned())
    }

    async fn save_reconcile(
        &self,
        intent_key: &IntentKey,
        snapshot: &ReconcileSnapshot,
    ) -> Result<LedgerRecord, LedgerError> {
        let mut st = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        let rec = st
            .records
            .get_mut(&key_id(intent_key))
            .ok_or_else(|| LedgerError::new("missing_record"))?;
        rec.reconciled = Some(snapshot.clone());
        Ok(rec.clone())
    }
}

impl CancelLedgerPort for TestBitgetLedger {
    async fn claim_cancel_sending(
        &self,
        request: &CancelClaimRequest,
    ) -> Result<ClaimDecision, LedgerError> {
        let decision = self.claim_inner(&request.claim)?;
        if matches!(decision, ClaimDecision::Claimed { .. }) {
            let zero = Qty::parse("0").map_err(|_| LedgerError::new("qty_err"))?;
            let mut st = self
                .inner
                .lock()
                .map_err(|_| LedgerError::new("lock_poisoned"))?;
            st.cancels.insert(
                key_id(&request.claim.intent_key),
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

    async fn mark_cancel_sent(
        &self,
        cancel_key: &IntentKey,
        input: &MarkCancelSentRequest,
    ) -> Result<CancelLinkRecord, LedgerError> {
        let mut st = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        let k = key_id(cancel_key);
        let rec = st
            .records
            .get_mut(&k)
            .ok_or_else(|| LedgerError::new("missing_record"))?;
        rec.state = LedgerState::Unknown {
            reason: format!("cancel_sent_pending_reconcile:{}", input.vendor_id),
            observed_at: input.observed_at,
        };
        let link = st
            .cancels
            .get_mut(&k)
            .ok_or_else(|| LedgerError::new("missing_cancel_link"))?;
        link.broker_cancel_id = Some(input.vendor_id.clone());
        link.link_state = CancelLinkState::Sent;
        Ok(link.clone())
    }

    async fn consume_cancel(
        &self,
        cancel_key: &IntentKey,
        broker_cancel_id: Option<&str>,
    ) -> Result<CancelLinkRecord, LedgerError> {
        let mut st = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        let link = st
            .cancels
            .get_mut(&key_id(cancel_key))
            .ok_or_else(|| LedgerError::new("missing_cancel_link"))?;
        link.broker_cancel_id = broker_cancel_id.map(str::to_owned);
        link.link_state = CancelLinkState::Consumed;
        Ok(link.clone())
    }

    async fn close_cancel_parent_closed(
        &self,
        cancel_key: &IntentKey,
    ) -> Result<CancelLinkRecord, LedgerError> {
        let mut st = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        let link = st
            .cancels
            .get_mut(&key_id(cancel_key))
            .ok_or_else(|| LedgerError::new("missing_cancel_link"))?;
        link.link_state = CancelLinkState::SupersededParentClosed;
        Ok(link.clone())
    }

    async fn expire_stale_sending_for_account(
        &self,
        _account_id: &str,
        _now: UtcInstant,
    ) -> Result<Vec<IntentKey>, LedgerError> {
        Ok(Vec::new())
    }

    async fn load_cancel_link(
        &self,
        cancel_key: &IntentKey,
    ) -> Result<Option<CancelLinkRecord>, LedgerError> {
        let st = self
            .inner
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        Ok(st.cancels.get(&key_id(cancel_key)).cloned())
    }
}
