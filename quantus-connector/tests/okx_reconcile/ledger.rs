use std::{collections::BTreeMap, future::Future, sync::Mutex, time::Duration};

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Money,
};
use quantus_connector::{
    okx_order_fingerprint, ApprovalRecord, AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey,
    LedgerError, LedgerRecord, LedgerState, OkxNewOrderRequest, OrderLedgerPort, OrderSide,
    PolicySnapshot, ReconcileSnapshot, Scope,
};
use time::OffsetDateTime;

use crate::server::FIXED_UNIX_SECS;

pub type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct LedgerInner {
    records: BTreeMap<IntentKey, LedgerRecord>,
    next_attempt_id: u64,
    fail_next_save_reconcile: Option<String>,
}

#[derive(Default)]
pub struct ReconcileLedger {
    inner: Mutex<LedgerInner>,
}

impl ReconcileLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn inject_next_save_reconcile_failure(&self, reason: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.fail_next_save_reconcile = Some(reason.to_owned());
        }
    }

    pub fn snapshot(&self, key: &IntentKey) -> Option<LedgerRecord> {
        self.inner
            .lock()
            .ok()
            .and_then(|guard| guard.records.get(key).cloned())
    }
}

impl OrderLedgerPort for ReconcileLedger {
    fn claim_sending<'a>(
        &'a self,
        request: &'a ClaimRequest,
    ) -> impl Future<Output = Result<ClaimDecision, LedgerError>> + Send + 'a {
        let decision = (|| {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| LedgerError::new("ledger_lock_poisoned"))?;
            if let Some(existing) = guard.records.get(&request.intent_key) {
                if existing.fingerprint != request.fingerprint {
                    return Ok(ClaimDecision::Conflict {
                        existing_fingerprint: existing.fingerprint.clone(),
                    });
                }
                return Ok(ClaimDecision::AlreadyClaimed(Box::new(existing.clone())));
            }
            guard.next_attempt_id += 1;
            let attempt_id = guard.next_attempt_id;
            guard.records.insert(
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
        async move { decision }
    }

    fn record_outcome<'a>(
        &'a self,
        intent_key: &'a IntentKey,
        attempt_id: u64,
        outcome: &'a AttemptOutcome,
    ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
        let result = (|| {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| LedgerError::new("ledger_lock_poisoned"))?;
            let record = guard
                .records
                .get_mut(intent_key)
                .ok_or_else(|| LedgerError::new("intent_not_found"))?;
            if record.attempt_id != attempt_id {
                return Err(LedgerError::new("attempt_id_mismatch"));
            }
            record.state = match outcome {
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
            Ok(record.clone())
        })();
        async move { result }
    }

    fn load_record<'a>(
        &'a self,
        intent_key: &'a IntentKey,
    ) -> impl Future<Output = Result<Option<LedgerRecord>, LedgerError>> + Send + 'a {
        let result = self
            .inner
            .lock()
            .map(|guard| guard.records.get(intent_key).cloned())
            .map_err(|_| LedgerError::new("ledger_lock_poisoned"));
        async move { result }
    }

    fn save_reconcile<'a>(
        &'a self,
        intent_key: &'a IntentKey,
        snapshot: &'a ReconcileSnapshot,
    ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
        let result = (|| {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| LedgerError::new("ledger_lock_poisoned"))?;
            if let Some(reason) = guard.fail_next_save_reconcile.take() {
                return Err(LedgerError::new(reason));
            }
            let record = guard
                .records
                .get_mut(intent_key)
                .ok_or_else(|| LedgerError::new("intent_not_found"))?;
            if record.intent_key.account_id != snapshot.account_id {
                return Err(LedgerError::new("account_mismatch"));
            }
            record.reconciled = Some(snapshot.clone());
            Ok(record.clone())
        })();
        async move { result }
    }
}

pub fn instant(secs: i64) -> Result<UtcInstant, Box<dyn std::error::Error>> {
    Ok(UtcInstant::from_offset(
        OffsetDateTime::from_unix_timestamp(secs)?,
    )?)
}

pub fn fixed_clock() -> Result<FixedClock, Box<dyn std::error::Error>> {
    Ok(FixedClock(instant(FIXED_UNIX_SECS)?))
}

pub fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub fn okx_intent(account_id: &str, inst_id: &str, side: OrderSide, leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: "round-rec-01".to_owned(),
        account_id: account_id.to_owned(),
        strategy_run_id: "strat-rec-01".to_owned(),
        instrument_id: inst_id.to_owned(),
        side,
        leg_seq,
    }
}

pub fn okx_policy(
    scope: &Scope,
    max_notional: &str,
    generation: u64,
) -> Result<PolicySnapshot, Box<dyn std::error::Error>> {
    Ok(PolicySnapshot {
        account_id: scope.account_ref.clone(),
        venue: scope.venue,
        market: scope.market,
        product: scope.product,
        mode: scope.mode,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        generation,
        max_notional: Money::parse(max_notional, Currency::new("USDT")?)?,
        expires_at: instant(FIXED_UNIX_SECS + 600)?,
    })
}

pub fn okx_order_approval(
    scope: &Scope,
    intent_key: &IntentKey,
    req: &OkxNewOrderRequest,
    generation: u64,
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    Ok(ApprovalRecord {
        intent_key: intent_key.clone(),
        fingerprint: okx_order_fingerprint(scope, req)?,
        generation,
        approval_ref: "approval-rec-01".to_owned(),
        approved_at: instant(FIXED_UNIX_SECS)?,
    })
}
