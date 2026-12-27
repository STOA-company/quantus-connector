use std::{collections::BTreeMap, future::Future, sync::Mutex};

use qb_types::{time::UtcInstant, Currency, Money, Price};
use quantus_connector::{
    dbfi_cancel_fingerprint, dbfi_order_fingerprint, ApprovalRecord, AttemptOutcome, ClaimDecision,
    ClaimRequest, DbfiCancelOrderRequest, DbfiNewOrderRequest, DbfiWriteGuard, IntentKey,
    LedgerError, LedgerRecord, LedgerState, Market, Mode, OrderLedgerPort, OrderSide,
    PolicySnapshot, Product, ReconcileSnapshot, Scope, Venue,
};
use time::OffsetDateTime;

use crate::server::FIXED_UNIX_SECS;

pub(crate) fn instant(secs: i64) -> Result<UtcInstant, Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(secs)?;
    Ok(UtcInstant::from_offset(dt)?)
}

pub(crate) fn intent(symbol: &str, side: OrderSide, leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: "round-dbfi-20261122-01".to_owned(),
        account_id: "acct-dbfi-ord-01".to_owned(),
        strategy_run_id: "strat-dbfi-01".to_owned(),
        instrument_id: symbol.to_owned(),
        side,
        leg_seq,
    }
}

pub(crate) fn policy(
    market: Market,
    mode: Mode,
    generation: u64,
    max_notional: &str,
) -> Result<PolicySnapshot, Box<dyn std::error::Error>> {
    let ccy = match market {
        Market::Kr => Currency::new("KRW")?,
        Market::Us | Market::Crypto => Currency::new("USD")?,
    };
    Ok(PolicySnapshot {
        account_id: "acct-dbfi-ord-01".to_owned(),
        venue: Venue::Dbfi,
        market,
        product: Product::Spot,
        mode,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        generation,
        max_notional: Money::parse(max_notional, ccy)?,
        expires_at: instant(FIXED_UNIX_SECS + 600)?,
    })
}

pub(crate) fn order_approval(
    scope: &Scope,
    key: &IntentKey,
    req: &DbfiNewOrderRequest,
    ref_price: Option<&Price>,
    generation: u64,
    approved_at: UtcInstant,
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    Ok(ApprovalRecord {
        intent_key: key.clone(),
        fingerprint: dbfi_order_fingerprint(scope, key, req, ref_price)?,
        generation,
        approval_ref: "approval-dbfi-ord-01".to_owned(),
        approved_at,
    })
}

pub(crate) fn cancel_approval(
    scope: &Scope,
    key: &IntentKey,
    req: &DbfiCancelOrderRequest,
    generation: u64,
    approved_at: UtcInstant,
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    Ok(ApprovalRecord {
        intent_key: key.clone(),
        fingerprint: dbfi_cancel_fingerprint(scope, key, req)?,
        generation,
        approval_ref: "approval-dbfi-cncl-01".to_owned(),
        approved_at,
    })
}

pub(crate) fn guard<'a>(
    policy: &'a PolicySnapshot,
    approval: &'a ApprovalRecord,
    intent_key: &'a IntentKey,
    scope: &'a Scope,
    market_reference_price: Option<&'a Price>,
) -> DbfiWriteGuard<'a> {
    DbfiWriteGuard {
        policy,
        approval,
        intent_key,
        scope,
        market_reference_price,
    }
}

#[derive(Default)]
struct LedgerInner {
    records: BTreeMap<IntentKey, LedgerRecord>,
    next_attempt_id: u64,
    claim_calls: usize,
    fail_next_claim: Option<String>,
    fail_next_record: Option<String>,
}

#[derive(Default)]
pub(crate) struct InMemoryDbfiLedger {
    inner: Mutex<LedgerInner>,
}

impl InMemoryDbfiLedger {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn claim_calls(&self) -> usize {
        self.inner.lock().map(|g| g.claim_calls).unwrap_or(0)
    }

    pub(crate) fn inject_next_claim_failure(&self, reason: &str) {
        if let Ok(mut g) = self.inner.lock() {
            g.fail_next_claim = Some(reason.to_owned());
        }
    }

    pub(crate) fn inject_next_record_failure(&self, reason: &str) {
        if let Ok(mut g) = self.inner.lock() {
            g.fail_next_record = Some(reason.to_owned());
        }
    }

    pub(crate) fn snapshot(&self, key: &IntentKey) -> Option<LedgerRecord> {
        self.inner
            .lock()
            .ok()
            .and_then(|g| g.records.get(key).cloned())
    }
}

impl OrderLedgerPort for InMemoryDbfiLedger {
    fn claim_sending<'a>(
        &'a self,
        request: &'a ClaimRequest,
    ) -> impl Future<Output = Result<ClaimDecision, LedgerError>> + Send + 'a {
        let decision = (|| {
            let mut g = self
                .inner
                .lock()
                .map_err(|_| LedgerError::new("lock_poisoned"))?;
            g.claim_calls += 1;
            if let Some(reason) = g.fail_next_claim.take() {
                return Err(LedgerError::new(reason));
            }
            if let Some(existing) = g.records.get(&request.intent_key) {
                if existing.fingerprint != request.fingerprint {
                    return Ok(ClaimDecision::Conflict {
                        existing_fingerprint: existing.fingerprint.clone(),
                    });
                }
                return Ok(ClaimDecision::AlreadyClaimed(Box::new(existing.clone())));
            }
            g.next_attempt_id += 1;
            let attempt_id = g.next_attempt_id;
            g.records.insert(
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
        let res = (|| {
            let mut g = self
                .inner
                .lock()
                .map_err(|_| LedgerError::new("lock_poisoned"))?;
            if let Some(reason) = g.fail_next_record.take() {
                return Err(LedgerError::new(reason));
            }
            let rec = g
                .records
                .get_mut(intent_key)
                .ok_or_else(|| LedgerError::new("intent_not_found"))?;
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
        async move { res }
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
            let rec = g
                .records
                .get_mut(intent_key)
                .ok_or_else(|| LedgerError::new("intent_not_found"))?;
            rec.reconciled = Some(snapshot.clone());
            Ok(rec.clone())
        })();
        async move { res }
    }
}
