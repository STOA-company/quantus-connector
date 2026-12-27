use std::{
    collections::BTreeMap,
    future::Future,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Mutex,
    },
    time::Duration,
};

use qb_types::{
    time::{Clock, Deadline, FixedClock, UtcInstant},
    Currency, Money, Price, Qty,
};
use quantus_connector::{
    ApprovalRecord, AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerError,
    LedgerRecord, LedgerState, Market, Mode, OrderLedgerPort, OrderRequest, OrderSide, OrderType,
    PayloadFingerprint, PolicySnapshot, Product, ReconcileSnapshot, Scope, TimeInForce, Venue,
};
use time::OffsetDateTime;

pub type TestResult = Result<(), Box<dyn std::error::Error>>;
pub const BASE_UNIX_SECS: i64 = 1_763_769_600;

pub fn instant(secs: i64) -> Result<UtcInstant, Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(secs)?;
    Ok(UtcInstant::from_offset(dt)?)
}

pub fn fixed_clock(secs: i64) -> Result<(FixedClock, UtcInstant), Box<dyn std::error::Error>> {
    let ts = instant(secs)?;
    Ok((FixedClock(ts), ts))
}

/// Test clock that succeeds for the first `succeed_calls` calls and fails thereafter.
pub struct FailAfterClock {
    instant: UtcInstant,
    succeed_calls: usize,
    calls: AtomicUsize,
}

impl FailAfterClock {
    pub fn new(instant: UtcInstant, succeed_calls: usize) -> Self {
        Self {
            instant,
            succeed_calls,
            calls: AtomicUsize::new(0),
        }
    }
}

impl Clock for FailAfterClock {
    fn now(&self) -> Result<UtcInstant, time::error::ComponentRange> {
        let count = self.calls.fetch_add(1, Ordering::AcqRel);
        if count < self.succeed_calls {
            Ok(self.instant)
        } else {
            OffsetDateTime::from_unix_timestamp(i64::MAX).and_then(UtcInstant::from_offset)
        }
    }
}

pub fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub fn pause(duration: Duration) {
    let (_tx, rx) = mpsc::channel::<()>();
    let _ = rx.recv_timeout(duration);
}

#[derive(Default)]
struct LedgerInner {
    records: BTreeMap<IntentKey, LedgerRecord>,
    account_generations: BTreeMap<String, u64>,
    next_attempt_id: u64,
    fail_next_claim: Option<String>,
    fail_next_record: Option<String>,
}

/// Test-only in-memory implementation of `OrderLedgerPort` (lives exclusively in `tests/`).
#[derive(Default)]
pub struct InMemoryOrderLedger {
    inner: Mutex<LedgerInner>,
}

impl InMemoryOrderLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_account_generation(&self, account_id: &str, generation: u64) {
        if let Ok(mut guard) = self.inner.lock() {
            guard
                .account_generations
                .insert(account_id.to_owned(), generation);
        }
    }

    pub fn inject_next_claim_failure(&self, reason: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.fail_next_claim = Some(reason.to_owned());
        }
    }

    pub fn inject_next_record_failure(&self, reason: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.fail_next_record = Some(reason.to_owned());
        }
    }

    pub fn snapshot(&self, key: &IntentKey) -> Option<LedgerRecord> {
        self.inner
            .lock()
            .ok()
            .and_then(|guard| guard.records.get(key).cloned())
    }
}

impl OrderLedgerPort for InMemoryOrderLedger {
    fn claim_sending<'a>(
        &'a self,
        request: &'a ClaimRequest,
    ) -> impl Future<Output = Result<ClaimDecision, LedgerError>> + Send + 'a {
        let decision = (|| {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| LedgerError::new("ledger_lock_poisoned"))?;
            if let Some(reason) = guard.fail_next_claim.take() {
                return Err(LedgerError::new(reason));
            }
            if let Some(existing) = guard.records.get(&request.intent_key) {
                if existing.fingerprint != request.fingerprint {
                    return Ok(ClaimDecision::Conflict {
                        existing_fingerprint: existing.fingerprint.clone(),
                    });
                }
                return Ok(ClaimDecision::AlreadyClaimed(Box::new(existing.clone())));
            }
            if let Some(&expected) = guard
                .account_generations
                .get(&request.intent_key.account_id)
            {
                if expected != request.generation {
                    return Ok(ClaimDecision::GenerationMismatch {
                        expected,
                        actual: request.generation,
                    });
                }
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
            if let Some(reason) = guard.fail_next_record.take() {
                return Err(LedgerError::new(reason));
            }
            let record = guard
                .records
                .get_mut(intent_key)
                .ok_or_else(|| LedgerError::new("intent_not_found"))?;
            if record.attempt_id != attempt_id {
                return Err(LedgerError::new("attempt_id_mismatch"));
            }
            record.state = outcome_to_state(outcome);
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
            let record = guard
                .records
                .get_mut(intent_key)
                .ok_or_else(|| LedgerError::new("intent_not_found"))?;
            record.reconciled = Some(snapshot.clone());
            Ok(record.clone())
        })();
        async move { result }
    }
}

fn outcome_to_state(outcome: &AttemptOutcome) -> LedgerState {
    match outcome {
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
    }
}

pub fn sample_intent(account_id: &str, leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: "round-20261122-01".to_owned(),
        account_id: account_id.to_owned(),
        strategy_run_id: "strat-run-09".to_owned(),
        instrument_id: "005930".to_owned(),
        side: OrderSide::Buy,
        leg_seq,
    }
}

pub fn sample_request(
    intent_key: IntentKey,
    qty: &str,
    price: &str,
    mode: Mode,
    request_id: &str,
) -> Result<OrderRequest, Box<dyn std::error::Error>> {
    Ok(OrderRequest {
        scope: Scope {
            venue: Venue::Dbfi,
            account_ref: intent_key.account_id.clone(),
            market: Market::Kr,
            product: Product::Spot,
            mode,
            request_id: request_id.to_owned(),
        },
        intent_key,
        order_type: OrderType::Limit,
        quantity: Qty::parse(qty)?,
        price: Price::parse(price, Currency::new("KRW")?)?,
        time_in_force: TimeInForce::Gtc,
    })
}

pub fn valid_policy(
    account_id: &str,
    generation: u64,
    max_notional: &str,
    expires_at: UtcInstant,
) -> Result<PolicySnapshot, Box<dyn std::error::Error>> {
    Ok(PolicySnapshot {
        account_id: account_id.to_owned(),
        venue: Venue::Dbfi,
        market: Market::Kr,
        product: Product::Spot,
        mode: Mode::Paper,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        generation,
        max_notional: Money::parse(max_notional, Currency::new("KRW")?)?,
        expires_at,
    })
}

pub fn valid_approval(
    request: &OrderRequest,
    generation: u64,
    approved_at: UtcInstant,
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    Ok(ApprovalRecord {
        intent_key: request.intent_key.clone(),
        fingerprint: PayloadFingerprint::compute(request)?,
        generation,
        approval_ref: "approval-batch-20261122-01".to_owned(),
        approved_at,
    })
}
