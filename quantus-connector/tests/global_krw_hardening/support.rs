//! Loopback mock server, in-memory ledger, and a collector that reports every violated case at once.
use std::{
    collections::{BTreeMap, VecDeque},
    fmt::Debug,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Observed, Qty,
};
use quantus_connector::{
    AttemptOutcome, CancelClaimRequest, CancelLedgerPort, CancelLinkRecord, ClaimDecision,
    ClaimRequest, IntentKey, KrwObserved, LedgerError, LedgerRecord, LedgerState,
    MarkCancelSentRequest, OrderLedgerPort, OrderSide, PayloadFingerprint, ReconcileSnapshot,
};
use rust_decimal::Decimal;
use serde_json::Value;
use time::OffsetDateTime;

pub type TestResult = Result<(), Box<dyn std::error::Error>>;
pub type Boxed<T> = Result<T, Box<dyn std::error::Error>>;

/// Shaped like real venue keys (mixed letters and digits) but synthetic.
pub const API_KEY: &str = "Synth3tic0Key9ForLeakTests7Zq";
pub const API_SECRET: &str = "Synth3tic0Secret8ForLeakTests5Xw";
pub const ACCOUNT: &str = "acct-test-1";
pub const NOW_SECS: i64 = 1_788_064_000;

pub fn at(secs: i64) -> Boxed<UtcInstant> {
    Ok(UtcInstant::from_offset(
        OffsetDateTime::from_unix_timestamp(secs)?,
    )?)
}

pub fn clock() -> Boxed<FixedClock> {
    Ok(FixedClock(at(NOW_SECS)?))
}

pub fn deadline() -> Boxed<Deadline> {
    Deadline::after(Duration::from_secs(10)).ok_or_else(|| "deadline overflow".into())
}

pub fn dec(text: &str) -> Boxed<Decimal> {
    Ok(Decimal::from_str_exact(text)?)
}

pub fn run<T>(future: impl std::future::Future<Output = Boxed<T>>) -> Boxed<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(future)
}

/// Single-threaded loopback HTTP server that answers queued `(status, body)` replies in order.
pub struct Mock {
    pub origin: String,
    addr: String,
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<String>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Mock {
    pub fn start(replies: Vec<(u16, String)>) -> Boxed<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?.to_string();
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (stop_flag, seen_log) = (Arc::clone(&stop), Arc::clone(&seen));
        let mut queue = VecDeque::from(replies);
        let handle = thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = incoming else { break };
                let Some(request) = read_request(&mut stream) else {
                    continue;
                };
                if let Ok(mut log) = seen_log.lock() {
                    log.push(request);
                }
                let (status, body) = queue
                    .pop_front()
                    .unwrap_or_else(|| (500, "no mock reply queued".to_owned()));
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                drop(stream.write_all(head.as_bytes()));
                drop(stream.write_all(body.as_bytes()));
            }
        });
        Ok(Self {
            origin: format!("http://{addr}"),
            addr,
            stop,
            seen,
            handle: Some(handle),
        })
    }

    pub fn ok(bodies: Vec<Value>) -> Boxed<Self> {
        Self::start(bodies.into_iter().map(|b| (200, b.to_string())).collect())
    }

    /// Raw request text (request line, headers, body) in arrival order.
    pub fn requests(&self) -> Vec<String> {
        self.seen.lock().map(|log| log.clone()).unwrap_or_default()
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        drop(TcpStream::connect(&self.addr));
        if let Some(handle) = self.handle.take() {
            drop(handle.join());
        }
    }
}

fn read_request(stream: &mut TcpStream) -> Option<String> {
    stream.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
    let mut bytes = Vec::new();
    let mut byte = [0_u8; 1];
    while !bytes.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).ok()?;
        bytes.extend_from_slice(&byte);
    }
    let head = String::from_utf8_lossy(&bytes).into_owned();
    let length = head
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0_u8; length];
    stream.read_exact(&mut body).ok()?;
    Some(head + &String::from_utf8_lossy(&body))
}

/// Collects every case that was trusted when it should have been refused.
#[derive(Default)]
pub struct Violations(Vec<String>);

impl Violations {
    pub fn check(&mut self, label: impl Into<String>, holds: bool) {
        if !holds {
            self.0.push(label.into());
        }
    }

    pub fn refused<T: Debug>(&mut self, label: impl Into<String>, observed: &Observed<T>) {
        self.check(label, matches!(observed, Observed::Unknown { .. }));
    }

    pub fn krw_refused<T>(&mut self, label: impl Into<String>, observed: &KrwObserved<T>) {
        self.check(label, matches!(observed, KrwObserved::Unknown { .. }));
    }

    pub fn finish(self) -> TestResult {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(format!("violations: {:#?}", self.0).into())
        }
    }
}

/// Returns a copy of `base` with `key` replaced, or removed when `value` is `None`.
pub fn with(base: &Value, key: &str, value: Option<Value>) -> Value {
    let mut out = base.clone();
    if let Some(obj) = out.as_object_mut() {
        match value {
            Some(value) => drop(obj.insert(key.to_owned(), value)),
            None => drop(obj.remove(key)),
        }
    }
    out
}

pub fn intent(symbol: &str, side: OrderSide, leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: "round-test".to_owned(),
        account_id: ACCOUNT.to_owned(),
        strategy_run_id: "run-test".to_owned(),
        instrument_id: symbol.to_owned(),
        side,
        leg_seq,
    }
}

/// A buy the venue already accepted as `vendor_id`.
pub fn accepted_buy(
    symbol: &str,
    currency: &str,
    qty: &str,
    vendor_id: &str,
) -> Boxed<LedgerRecord> {
    let requested = Qty::parse(qty)?;
    Ok(LedgerRecord {
        intent_key: intent(symbol, OrderSide::Buy, 1),
        fingerprint: PayloadFingerprint::parse_hex("a".repeat(64))?,
        client_order_id: "cid-1".to_owned(),
        requested_qty: requested.clone(),
        order_currency: Currency::new(currency)?,
        generation: 1,
        attempt_id: 1,
        state: LedgerState::Accepted {
            vendor_id: vendor_id.to_owned(),
            accepted_qty: requested,
            observed_at: at(NOW_SECS)?,
        },
        reconciled: None,
    })
}

#[derive(Default)]
pub struct Ledger {
    records: Mutex<BTreeMap<IntentKey, LedgerRecord>>,
}

impl Ledger {
    pub fn seeded(record: LedgerRecord) -> Self {
        Self {
            records: Mutex::new(BTreeMap::from([(record.intent_key.clone(), record)])),
        }
    }

    pub fn get(&self, key: &IntentKey) -> Option<LedgerRecord> {
        self.records.lock().ok()?.get(key).cloned()
    }

    fn update(
        &self,
        key: &IntentKey,
        apply: impl FnOnce(&mut LedgerRecord),
    ) -> Result<LedgerRecord, LedgerError> {
        let mut records = self
            .records
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        let record = records
            .get_mut(key)
            .ok_or_else(|| LedgerError::new("missing_intent"))?;
        apply(record);
        Ok(record.clone())
    }
}

impl OrderLedgerPort for Ledger {
    async fn claim_sending(&self, request: &ClaimRequest) -> Result<ClaimDecision, LedgerError> {
        let mut records = self
            .records
            .lock()
            .map_err(|_| LedgerError::new("lock_poisoned"))?;
        if let Some(existing) = records.get(&request.intent_key) {
            return Ok(ClaimDecision::AlreadyClaimed(Box::new(existing.clone())));
        }
        records.insert(
            request.intent_key.clone(),
            LedgerRecord {
                intent_key: request.intent_key.clone(),
                fingerprint: request.fingerprint.clone(),
                client_order_id: request.client_order_id.clone(),
                requested_qty: request.requested_qty.clone(),
                order_currency: request.order_currency.clone(),
                generation: request.generation,
                attempt_id: 1,
                state: LedgerState::Sending,
                reconciled: None,
            },
        );
        Ok(ClaimDecision::Claimed { attempt_id: 1 })
    }

    async fn record_outcome(
        &self,
        intent_key: &IntentKey,
        _attempt_id: u64,
        outcome: &AttemptOutcome,
    ) -> Result<LedgerRecord, LedgerError> {
        let state = match outcome.clone() {
            AttemptOutcome::NotSent {
                reason,
                observed_at,
            } => LedgerState::NotSent {
                reason,
                observed_at,
            },
            AttemptOutcome::Accepted {
                vendor_id,
                accepted_qty,
                observed_at,
            } => LedgerState::Accepted {
                vendor_id,
                accepted_qty,
                observed_at,
            },
            AttemptOutcome::Rejected {
                reason,
                observed_at,
            } => LedgerState::Rejected {
                reason,
                observed_at,
            },
            AttemptOutcome::Unknown {
                reason,
                observed_at,
            } => LedgerState::Unknown {
                reason,
                observed_at,
            },
        };
        self.update(intent_key, |record| record.state = state)
    }

    async fn load_record(&self, key: &IntentKey) -> Result<Option<LedgerRecord>, LedgerError> {
        Ok(self.get(key))
    }

    async fn save_reconcile(
        &self,
        intent_key: &IntentKey,
        snapshot: &ReconcileSnapshot,
    ) -> Result<LedgerRecord, LedgerError> {
        self.update(intent_key, |record| {
            record.reconciled = Some(snapshot.clone());
        })
    }
}

impl CancelLedgerPort for Ledger {
    async fn claim_cancel_sending(
        &self,
        input: &CancelClaimRequest,
    ) -> Result<ClaimDecision, LedgerError> {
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
