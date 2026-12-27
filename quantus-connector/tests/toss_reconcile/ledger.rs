use std::{collections::BTreeMap, future::Future, sync::Mutex, time::Duration};

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Money, Secret,
};
use quantus_connector::{
    toss_order_fingerprint, ApprovalRecord, AttemptOutcome, Broker, BrokerConfig, ClaimDecision,
    ClaimRequest, IntentKey, LedgerError, LedgerRecord, LedgerState, Market, Mode, OrderLedgerPort,
    OrderSide, PolicySnapshot, Product, ReadOnly, ReconcileSnapshot, Scope, TossConfig,
    TossCredentials, TossEnv, TossNewOrderRequest, TossOrderClient, Venue,
};
use time::{Date, Month, PrimitiveDateTime, Time, UtcOffset};

use crate::server::{TEST_ACCOUNT_SEQ, TEST_TOKEN};

pub type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct LedgerInner {
    records: BTreeMap<IntentKey, LedgerRecord>,
    next_attempt_id: u64,
    fail_next_save_reconcile: Option<String>,
}

#[derive(Default)]
pub struct TestLedger {
    inner: Mutex<LedgerInner>,
}

impl TestLedger {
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
            .and_then(|g| g.records.get(key).cloned())
    }
}

impl OrderLedgerPort for TestLedger {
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
                return Err(LedgerError::new("cross_account_reconcile_forbidden"));
            }
            record.reconciled = Some(snapshot.clone());
            Ok(record.clone())
        })();
        async move { result }
    }
}

pub fn in_session_clock() -> Result<FixedClock, Box<dyn std::error::Error>> {
    let dt = PrimitiveDateTime::new(
        Date::from_calendar_date(2026, Month::October, 16)?,
        Time::from_hms(14, 0, 0)?,
    )
    .assume_offset(UtcOffset::UTC);
    Ok(FixedClock(UtcInstant::from_offset(dt)?))
}

pub fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub fn build_broker_and_client(
    origin: &str,
) -> Result<(Broker<ReadOnly>, TossOrderClient), Box<dyn std::error::Error>> {
    let mk = || {
        TossConfig::new(
            TossEnv::Mock,
            origin,
            TossCredentials::new(Secret::new(TEST_TOKEN.to_owned())),
            TEST_ACCOUNT_SEQ,
        )
        .with_allow_us_pilot(true)
        .with_allow_us_fractional(true)
        .with_dry_run(false)
    };
    let broker = Broker::read_only(BrokerConfig::new().with_toss(mk()))?;
    let client = TossOrderClient::new(mk())?;
    Ok((broker, client))
}

pub fn scope(market: Market) -> Scope {
    Scope {
        venue: Venue::Toss,
        account_ref: "acct-toss-rec-01".to_owned(),
        market,
        product: Product::Spot,
        mode: Mode::Demo,
        request_id: "req-toss-rec-01".to_owned(),
    }
}

pub fn intent(account_id: &str, symbol: &str, side: OrderSide, leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: "round-rec-01".to_owned(),
        account_id: account_id.to_owned(),
        strategy_run_id: "strat-rec-01".to_owned(),
        instrument_id: symbol.to_owned(),
        side,
        leg_seq,
    }
}

pub fn policy(
    sc: &Scope,
    max_notional: &str,
    ccy: &str,
    now: UtcInstant,
) -> Result<PolicySnapshot, Box<dyn std::error::Error>> {
    let exp = UtcInstant::from_offset(now.utc() + Duration::from_secs(600))?;
    Ok(PolicySnapshot {
        account_id: sc.account_ref.clone(),
        venue: sc.venue,
        market: sc.market,
        product: sc.product,
        mode: sc.mode,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        generation: 1,
        max_notional: Money::parse(max_notional, Currency::new(ccy)?)?,
        expires_at: exp,
    })
}

pub fn approval(
    sc: &Scope,
    key: &IntentKey,
    req: &TossNewOrderRequest,
    now: UtcInstant,
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    Ok(ApprovalRecord {
        intent_key: key.clone(),
        fingerprint: toss_order_fingerprint(sc, req)?,
        generation: 1,
        approval_ref: "approval-rec-01".to_owned(),
        approved_at: now,
    })
}
