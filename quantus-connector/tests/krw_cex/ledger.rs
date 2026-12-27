//! In-memory durable `OrderLedgerPort` test double + double-evidence guard builders.
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex,
    },
};

use qb_types::{time::UtcInstant, Currency, Money};
use quantus_connector::{
    ApprovalRecord, AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, KrwPolicySnapshot,
    KrwScope, KrwVenue, LedgerError, LedgerRecord, LedgerState, Market, Mode, OrderLedgerPort,
    OrderSide, PayloadFingerprint, Product, ReconcileSnapshot,
};

use crate::server::{instant_at, BASE_UNIX_SECS};

pub struct MemLedger {
    records: Mutex<BTreeMap<IntentKey, LedgerRecord>>,
    next_attempt: AtomicU64,
    fail_record_outcome: AtomicBool,
    cancel_claims: Mutex<Vec<quantus_connector::CancelClaimRequest>>,
}

impl MemLedger {
    pub fn new() -> Self {
        Self {
            records: Mutex::new(BTreeMap::new()),
            next_attempt: AtomicU64::new(1),
            fail_record_outcome: AtomicBool::new(false),
            cancel_claims: Mutex::new(Vec::new()),
        }
    }

    /// Seeds a parent record exactly as a store would return it.
    pub fn insert(&self, rec: LedgerRecord) {
        if let Ok(mut guard) = self.records.lock() {
            guard.insert(rec.intent_key.clone(), rec);
        }
    }

    /// Every cancel claim that reached the ledger port, in order.
    pub fn cancel_claims(&self) -> Vec<quantus_connector::CancelClaimRequest> {
        self.cancel_claims
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn set_fail_record_outcome(&self, fail: bool) {
        self.fail_record_outcome.store(fail, Ordering::SeqCst);
    }

    pub fn get(&self, key: &IntentKey) -> Option<LedgerRecord> {
        self.records.lock().ok()?.get(key).cloned()
    }
}

impl OrderLedgerPort for MemLedger {
    async fn claim_sending(&self, request: &ClaimRequest) -> Result<ClaimDecision, LedgerError> {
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
            if existing.generation != request.generation {
                return Ok(ClaimDecision::GenerationMismatch {
                    expected: existing.generation,
                    actual: request.generation,
                });
            }
            return Ok(ClaimDecision::AlreadyClaimed(Box::new(existing.clone())));
        }
        let attempt_id = self.next_attempt.fetch_add(1, Ordering::SeqCst);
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
        guard.insert(request.intent_key.clone(), rec);
        Ok(ClaimDecision::Claimed { attempt_id })
    }

    async fn record_outcome(
        &self,
        intent_key: &IntentKey,
        attempt_id: u64,
        outcome: &AttemptOutcome,
    ) -> Result<LedgerRecord, LedgerError> {
        if self.fail_record_outcome.load(Ordering::SeqCst) {
            return Err(LedgerError::new("injected_persist_error"));
        }
        let mut guard = self
            .records
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        let rec = guard
            .get_mut(intent_key)
            .ok_or_else(|| LedgerError::new("missing_intent"))?;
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
    }

    async fn load_record(
        &self,
        intent_key: &IntentKey,
    ) -> Result<Option<LedgerRecord>, LedgerError> {
        let guard = self
            .records
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        Ok(guard.get(intent_key).cloned())
    }

    async fn save_reconcile(
        &self,
        intent_key: &IntentKey,
        snapshot: &ReconcileSnapshot,
    ) -> Result<LedgerRecord, LedgerError> {
        let mut guard = self
            .records
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        let rec = guard
            .get_mut(intent_key)
            .ok_or_else(|| LedgerError::new("missing_intent"))?;
        rec.reconciled = Some(snapshot.clone());
        Ok(rec.clone())
    }
}

pub fn demo_scope(venue: KrwVenue) -> KrwScope {
    KrwScope::spot(venue, "acct-krw-1", Mode::Demo, "req-krw-001")
}

pub fn make_intent(round_id: &str, symbol: &str, side: OrderSide, leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: round_id.to_owned(),
        account_id: "acct-krw-1".to_owned(),
        strategy_run_id: "run-1".to_owned(),
        instrument_id: symbol.to_owned(),
        side,
        leg_seq,
    }
}

pub fn allow_policy(
    venue: KrwVenue,
    max_krw: &str,
) -> Result<KrwPolicySnapshot, Box<dyn std::error::Error>> {
    let krw = Currency::new("KRW")?;
    Ok(KrwPolicySnapshot {
        account_id: "acct-krw-1".to_owned(),
        venue,
        market: Market::Crypto,
        product: Product::Spot,
        mode: Mode::Demo,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        generation: 1,
        max_notional: Money::parse(max_krw, krw)?,
        expires_at: instant_at(BASE_UNIX_SECS + 3600)?,
    })
}

pub fn approval_for(
    intent_key: &IntentKey,
    fingerprint: PayloadFingerprint,
    approved_at: UtcInstant,
) -> ApprovalRecord {
    ApprovalRecord {
        intent_key: intent_key.clone(),
        fingerprint,
        generation: 1,
        approval_ref: "apr-krw-test-1".to_owned(),
        approved_at,
    }
}

use quantus_connector::{
    CancelClaimRequest, CancelLedgerPort, CancelLinkRecord, MarkCancelSentRequest,
};
impl CancelLedgerPort for MemLedger {
    async fn claim_cancel_sending(
        &self,
        input: &CancelClaimRequest,
    ) -> Result<ClaimDecision, LedgerError> {
        if input.claim.requested_qty.value() == "0" || self.get(&input.parent_key).is_none() {
            return Err(LedgerError::new("invalid cancel"));
        }
        self.cancel_claims
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?
            .push(input.clone());
        self.claim_sending(&input.claim).await
    }

    async fn mark_cancel_sent(
        &self,
        _: &IntentKey,
        _: &MarkCancelSentRequest,
    ) -> Result<CancelLinkRecord, LedgerError> {
        Err(LedgerError::new("unavailable"))
    }

    async fn consume_cancel(
        &self,
        _: &IntentKey,
        _: Option<&str>,
    ) -> Result<CancelLinkRecord, LedgerError> {
        Err(LedgerError::new("unavailable"))
    }

    async fn close_cancel_parent_closed(
        &self,
        _: &IntentKey,
    ) -> Result<CancelLinkRecord, LedgerError> {
        Err(LedgerError::new("unavailable"))
    }

    async fn expire_stale_sending_for_account(
        &self,
        _: &str,
        _: UtcInstant,
    ) -> Result<Vec<IntentKey>, LedgerError> {
        Err(LedgerError::new("unavailable"))
    }

    async fn load_cancel_link(
        &self,
        _: &IntentKey,
    ) -> Result<Option<CancelLinkRecord>, LedgerError> {
        Ok(None)
    }
}
