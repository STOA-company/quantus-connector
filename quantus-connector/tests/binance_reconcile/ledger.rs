use std::{collections::BTreeMap, future::Future, sync::Mutex, time::Duration};

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Qty, Secret,
};
use quantus_connector::{
    AttemptOutcome, BinanceConfig, BinanceCredentials, Broker, BrokerConfig, ClaimDecision,
    ClaimRequest, IntentKey, LedgerError, LedgerRecord, LedgerState, Market, Mode, OrderLedgerPort,
    OrderSide, PayloadFingerprint, Product, ReconcileSnapshot, Scope, Venue,
};
use time::OffsetDateTime;

use crate::server::{FIXED_UNIX_SECS, TEST_KEY, TEST_SECRET};

pub type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Default)]
struct LedgerInner {
    records: BTreeMap<IntentKey, LedgerRecord>,
    save_calls: usize,
    fail_next_save: Option<String>,
}

#[derive(Default)]
pub struct ReconcileLedger {
    inner: Mutex<LedgerInner>,
}

impl ReconcileLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn save_calls(&self) -> usize {
        self.inner.lock().map(|g| g.save_calls).unwrap_or(0)
    }

    pub fn inject_next_save_failure(&self, reason: &str) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.fail_next_save = Some(reason.to_owned());
        }
    }

    pub fn seed_accepted(
        &self,
        key: IntentKey,
        client_order_id: &str,
        vendor_id: &str,
        qty: &str,
        currency: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let observed_at = instant(FIXED_UNIX_SECS)?;
        let q = Qty::parse(qty)?;
        let fp = PayloadFingerprint::parse_hex("a".repeat(64))?;
        let rec = LedgerRecord {
            intent_key: key.clone(),
            fingerprint: fp,
            client_order_id: client_order_id.to_owned(),
            requested_qty: q.clone(),
            order_currency: Currency::new(currency)?,
            generation: 1,
            attempt_id: 1,
            state: LedgerState::Accepted {
                vendor_id: vendor_id.to_owned(),
                accepted_qty: q,
                observed_at,
            },
            reconciled: None,
        };
        if let Ok(mut guard) = self.inner.lock() {
            guard.records.insert(key, rec);
        }
        Ok(())
    }

    pub fn snapshot(&self, key: &IntentKey) -> Option<LedgerRecord> {
        self.inner
            .lock()
            .ok()
            .and_then(|g| g.records.get(key).cloned())
    }
}

impl OrderLedgerPort for ReconcileLedger {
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
            guard.save_calls += 1;
            if let Some(reason) = guard.fail_next_save.take() {
                return Err(LedgerError::new(reason));
            }
            let rec = guard
                .records
                .get_mut(intent_key)
                .ok_or_else(|| LedgerError::new("intent_not_found"))?;
            if rec.intent_key.account_id != snapshot.account_id {
                return Err(LedgerError::new("cross_account_save_rejected"));
            }
            rec.reconciled = Some(snapshot.clone());
            Ok(rec.clone())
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

pub fn scope(product: Product, mode: Mode) -> Scope {
    Scope {
        venue: Venue::Binance,
        account_ref: "acct-binance-rec-01".to_owned(),
        market: Market::Crypto,
        product,
        mode,
        request_id: "req-binance-rec-01".to_owned(),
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

pub fn build_broker(
    spot_origin: Option<&str>,
    linear_origin: Option<&str>,
) -> Result<Broker, Box<dyn std::error::Error>> {
    let creds = BinanceCredentials::new(
        Secret::new(TEST_KEY.to_owned()),
        Secret::new(TEST_SECRET.to_owned()),
    );
    let mut cfg = BinanceConfig::new(creds);
    if let Some(s) = spot_origin {
        cfg = cfg.with_spot_base_url(s);
    }
    if let Some(l) = linear_origin {
        cfg = cfg.with_linear_base_url(l);
    }
    Ok(Broker::read_only(BrokerConfig::new().with_binance(cfg))?)
}
