use std::{collections::BTreeMap, future::Future, sync::Mutex, time::Duration};

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Money, Secret,
};
use quantus_connector::{
    binance_attached_exit_fingerprint, binance_cancel_algo_fingerprint, binance_cancel_fingerprint,
    binance_order_fingerprint, ApprovalRecord, AttemptOutcome, BinanceAttachedExitRequest,
    BinanceCancelAlgoOrderRequest, BinanceCancelOrderRequest, BinanceConfig, BinanceCredentials,
    BinanceNewOrderRequest, BinanceOrderClient, ClaimDecision, ClaimRequest, IntentKey,
    LedgerError, LedgerRecord, LedgerState, Market, Mode, OrderLedgerPort, OrderSide,
    PolicySnapshot, Product, ReconcileSnapshot, Scope, Venue,
};
use time::OffsetDateTime;

use crate::server::{FIXED_UNIX_SECS, TEST_KEY, TEST_SECRET};

pub type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct LedgerInner {
    records: BTreeMap<IntentKey, LedgerRecord>,
    next_attempt_id: u64,
    claim_calls: usize,
    fail_next_claim: Option<String>,
    fail_next_record_outcome: Option<String>,
}

#[derive(Default)]
pub struct TestLedger {
    inner: Mutex<LedgerInner>,
}

impl TestLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn claim_calls(&self) -> usize {
        self.inner.lock().map(|g| g.claim_calls).unwrap_or(0)
    }

    pub fn inject_next_claim_failure(&self, reason: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.fail_next_claim = Some(reason.to_owned());
        }
    }

    pub fn inject_next_record_outcome_failure(&self, reason: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.fail_next_record_outcome = Some(reason.to_owned());
        }
    }

    pub fn insert_record(&self, rec: LedgerRecord) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.records.insert(rec.intent_key.clone(), rec);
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
            guard.claim_calls += 1;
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
            if let Some(reason) = guard.fail_next_record_outcome.take() {
                return Err(LedgerError::new(reason));
            }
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

pub fn creds() -> BinanceCredentials {
    BinanceCredentials::new(
        Secret::new(TEST_KEY.to_owned()),
        Secret::new(TEST_SECRET.to_owned()),
    )
}

pub fn build_client(
    spot_origin: Option<&str>,
    linear_origin: Option<&str>,
    dry_run: bool,
) -> Result<BinanceOrderClient, Box<dyn std::error::Error>> {
    let mut cfg = BinanceConfig::new(creds()).with_dry_run(dry_run);
    if let Some(s) = spot_origin {
        cfg = cfg.with_spot_base_url(s);
    }
    if let Some(l) = linear_origin {
        cfg = cfg.with_linear_base_url(l);
    }
    Ok(BinanceOrderClient::new(cfg)?)
}

pub fn scope(product: Product, mode: Mode) -> Scope {
    Scope {
        venue: Venue::Binance,
        account_ref: "acct-binance-ord-01".to_owned(),
        market: Market::Crypto,
        product,
        mode,
        request_id: "req-binance-ord-01".to_owned(),
    }
}

pub fn intent(account_id: &str, symbol: &str, side: OrderSide, leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: "round-bin-01".to_owned(),
        account_id: account_id.to_owned(),
        strategy_run_id: "strat-bin-01".to_owned(),
        instrument_id: symbol.to_owned(),
        side,
        leg_seq,
    }
}

pub fn policy(
    sc: &Scope,
    max_notional: &str,
    generation: u64,
) -> Result<PolicySnapshot, Box<dyn std::error::Error>> {
    Ok(PolicySnapshot {
        account_id: sc.account_ref.clone(),
        venue: sc.venue,
        market: sc.market,
        product: sc.product,
        mode: sc.mode,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        generation,
        max_notional: Money::parse(max_notional, Currency::new("USDT")?)?,
        expires_at: instant(FIXED_UNIX_SECS + 600)?,
    })
}

pub fn order_approval(
    sc: &Scope,
    key: &IntentKey,
    req: &BinanceNewOrderRequest,
    generation: u64,
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    Ok(ApprovalRecord {
        intent_key: key.clone(),
        fingerprint: binance_order_fingerprint(sc, req)?,
        generation,
        approval_ref: "approval-bin-ord-01".to_owned(),
        approved_at: instant(FIXED_UNIX_SECS)?,
    })
}

pub fn cancel_approval(
    sc: &Scope,
    key: &IntentKey,
    req: &BinanceCancelOrderRequest,
    generation: u64,
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    Ok(ApprovalRecord {
        intent_key: key.clone(),
        fingerprint: binance_cancel_fingerprint(sc, req)?,
        generation,
        approval_ref: "approval-bin-cncl-01".to_owned(),
        approved_at: instant(FIXED_UNIX_SECS)?,
    })
}

pub fn exit_approval(
    sc: &Scope,
    key: &IntentKey,
    req: &BinanceAttachedExitRequest,
    generation: u64,
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    Ok(ApprovalRecord {
        intent_key: key.clone(),
        fingerprint: binance_attached_exit_fingerprint(sc, req)?,
        generation,
        approval_ref: "approval-bin-exit-01".to_owned(),
        approved_at: instant(FIXED_UNIX_SECS)?,
    })
}

pub fn cancel_algo_approval(
    sc: &Scope,
    key: &IntentKey,
    req: &BinanceCancelAlgoOrderRequest,
    generation: u64,
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    Ok(ApprovalRecord {
        intent_key: key.clone(),
        fingerprint: binance_cancel_algo_fingerprint(sc, req)?,
        generation,
        approval_ref: "approval-bin-cncl-algo-01".to_owned(),
        approved_at: instant(FIXED_UNIX_SECS)?,
    })
}
