use std::{
    collections::BTreeMap,
    future::Future,
    sync::{mpsc, Mutex},
    time::Duration,
};

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Money, Price, Qty,
};
use quantus_connector::{
    ApprovalRecord, AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerError,
    LedgerRecord, LedgerState, Market, Mode, OrderLedgerPort, OrderRequest, OrderSide, OrderType,
    PayloadFingerprint, PolicySnapshot, Product, ReconcileSnapshot, ReconcileWireEvent, Scope,
    TimeInForce, Venue,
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
    next_attempt_id: u64,
}

/// Test-only in-memory `OrderLedgerPort` keyed by `IntentKey` (isolated per `account_id`).
#[derive(Default)]
pub struct ReconcileTestLedger {
    inner: Mutex<LedgerInner>,
}

impl ReconcileTestLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self, key: &IntentKey) -> Option<LedgerRecord> {
        self.inner
            .lock()
            .ok()
            .and_then(|guard| guard.records.get(key).cloned())
    }
}

impl OrderLedgerPort for ReconcileTestLedger {
    fn claim_sending<'a>(
        &'a self,
        request: &'a ClaimRequest,
    ) -> impl Future<Output = Result<ClaimDecision, LedgerError>> + Send + 'a {
        let res = (|| {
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
        async move { res }
    }

    fn record_outcome<'a>(
        &'a self,
        intent_key: &'a IntentKey,
        attempt_id: u64,
        outcome: &'a AttemptOutcome,
    ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
        let res = (|| {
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
        async move { res }
    }

    fn load_record<'a>(
        &'a self,
        intent_key: &'a IntentKey,
    ) -> impl Future<Output = Result<Option<LedgerRecord>, LedgerError>> + Send + 'a {
        let res = self
            .inner
            .lock()
            .map(|guard| guard.records.get(intent_key).cloned())
            .map_err(|_| LedgerError::new("ledger_lock_poisoned"));
        async move { res }
    }

    fn save_reconcile<'a>(
        &'a self,
        intent_key: &'a IntentKey,
        snapshot: &'a ReconcileSnapshot,
    ) -> impl Future<Output = Result<LedgerRecord, LedgerError>> + Send + 'a {
        let res = (|| {
            let mut guard = self
                .inner
                .lock()
                .map_err(|_| LedgerError::new("ledger_lock_poisoned"))?;
            let record = guard
                .records
                .get_mut(intent_key)
                .ok_or_else(|| LedgerError::new("intent_not_found"))?;
            if record.intent_key.account_id != snapshot.account_id {
                return Err(LedgerError::new("cross_account_save_forbidden"));
            }
            record.reconciled = Some(snapshot.clone());
            Ok(record.clone())
        })();
        async move { res }
    }
}

pub fn make_order(
    account_id: &str,
    qty: &str,
    price: &str,
    ccy: &str,
    now: UtcInstant,
    expires: UtcInstant,
) -> Result<(OrderRequest, PolicySnapshot, ApprovalRecord), Box<dyn std::error::Error>> {
    let key = IntentKey {
        round_id: "round-reconcile-01".to_owned(),
        account_id: account_id.to_owned(),
        strategy_run_id: "strat-reconcile-01".to_owned(),
        instrument_id: "BTC-USDT".to_owned(),
        side: OrderSide::Buy,
        leg_seq: 1,
    };
    let req = OrderRequest {
        scope: Scope {
            venue: Venue::Binance,
            account_ref: account_id.to_owned(),
            market: Market::Crypto,
            product: Product::Spot,
            mode: Mode::Paper,
            request_id: format!("req-{account_id}"),
        },
        intent_key: key,
        order_type: OrderType::Limit,
        quantity: Qty::parse(qty)?,
        price: Price::parse(price, Currency::new(ccy)?)?,
        time_in_force: TimeInForce::Gtc,
    };
    let policy = PolicySnapshot {
        account_id: account_id.to_owned(),
        venue: Venue::Binance,
        market: Market::Crypto,
        product: Product::Spot,
        mode: Mode::Paper,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        generation: 1,
        max_notional: Money::parse("1000000", Currency::new(ccy)?)?,
        expires_at: expires,
    };
    let approval = ApprovalRecord {
        intent_key: req.intent_key.clone(),
        fingerprint: PayloadFingerprint::compute(&req)?,
        generation: 1,
        approval_ref: "approval-reconcile-01".to_owned(),
        approved_at: now,
    };
    Ok((req, policy, approval))
}

pub fn fill_event(
    execution_id: &str,
    account_id: &str,
    client_order_id: &str,
    vendor_id: &str,
    qty: &str,
    sequence: u64,
) -> ReconcileWireEvent {
    ReconcileWireEvent::Fill {
        execution_id: execution_id.to_owned(),
        account_id: account_id.to_owned(),
        client_order_id: client_order_id.to_owned(),
        vendor_id: vendor_id.to_owned(),
        qty: qty.to_owned(),
        price: "50000".to_owned(),
        currency: "USDT".to_owned(),
        sequence,
        occurred_at_unix_secs: BASE_UNIX_SECS + i64::try_from(sequence).unwrap_or(0),
    }
}

pub fn cancel_event(
    cancel_id: &str,
    account_id: &str,
    client_order_id: &str,
    vendor_id: &str,
    qty: &str,
    sequence: u64,
) -> ReconcileWireEvent {
    ReconcileWireEvent::Cancel {
        cancel_id: cancel_id.to_owned(),
        account_id: account_id.to_owned(),
        client_order_id: client_order_id.to_owned(),
        vendor_id: vendor_id.to_owned(),
        qty: qty.to_owned(),
        sequence,
        occurred_at_unix_secs: BASE_UNIX_SECS + i64::try_from(sequence).unwrap_or(0),
    }
}
