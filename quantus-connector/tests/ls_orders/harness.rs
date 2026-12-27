use std::{
    collections::VecDeque,
    io::{Read, Write},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Money, Price, Qty, Secret,
};
use quantus_connector::{
    ls_cancel_fingerprint, ls_order_fingerprint, ApprovalRecord, Broker, BrokerConfig, IntentKey,
    LsCancelOrderRequest, LsConfig, LsNewOrderRequest, LsOrderClient, LsOrderType, LsUsVenue,
    Market, Mode, OrderSide, PolicySnapshot, Product, ReadOnly, Scope, Venue,
};
use serde_json::Value;
use time::OffsetDateTime;
use tokio::net::TcpListener;

pub use crate::pg_faithful_ledger::{
    PgFaithfulTestLedger, ERR_ACCEPTED_EXCEEDS_REQUESTED, ERR_ACCOUNT_FROZEN_UNKNOWN,
    ERR_ACCOUNT_MISMATCH, ERR_INVALID_STATE_TRANSITION, ERR_INVALID_UNKNOWN_RESOLUTION,
    ERR_RECONCILE_CONFLICT,
};

pub type TestResult = Result<(), Box<dyn std::error::Error>>;
pub const FIXED_UNIX_SECS: i64 = 1_763_769_600;
pub const ACCT_REF: &str = "12345678901";
pub const ORD_DT: &str = "20261127";

#[derive(Debug, Clone)]
pub struct CapturedReq {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub raw_body: Vec<u8>,
}

impl CapturedReq {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn body_json(&self) -> Result<Value, Box<dyn std::error::Error>> {
        Ok(serde_json::from_slice(&self.raw_body)?)
    }
}

#[derive(Clone)]
pub enum MockReply {
    Json {
        status: u16,
        body: String,
        extra_headers: String,
    },
    DropTcp,
}

pub fn json_ok(body: impl Into<String>) -> MockReply {
    MockReply::Json {
        status: 200,
        body: body.into(),
        extra_headers: String::new(),
    }
}

pub fn json_status(status: u16, body: impl Into<String>) -> MockReply {
    MockReply::Json {
        status,
        body: body.into(),
        extra_headers: String::new(),
    }
}

pub fn us_page_done(body: impl Into<String>) -> MockReply {
    MockReply::Json {
        status: 200,
        body: body.into(),
        extra_headers: "tr_cont: N\r\ntr_cont_key: \r\n".to_owned(),
    }
}

pub fn us_page_cont(body: impl Into<String>, key: &str) -> MockReply {
    MockReply::Json {
        status: 200,
        body: body.into(),
        extra_headers: format!("tr_cont: Y\r\ntr_cont_key: {key}\r\n"),
    }
}

pub struct MockLsOrderServer {
    pub origin: String,
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<CapturedReq>>>,
    handle: thread::JoinHandle<Result<(), std::io::Error>>,
}

impl MockLsOrderServer {
    pub fn start(replies: Vec<MockReply>) -> Result<Self, std::io::Error> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
        let queue_ref = Arc::clone(&queue);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_ref = Arc::clone(&seen);
        let (tx, rx) = std::sync::mpsc::channel::<Result<String, String>>();
        let handle = thread::spawn(move || run_loop(stop_flag, queue_ref, seen_ref, tx));
        let origin = rx
            .recv()
            .map_err(|_| std::io::Error::other("mock order server closed"))?
            .map_err(std::io::Error::other)?;
        Ok(Self {
            origin,
            stop,
            seen,
            handle,
        })
    }

    pub fn finish(self) -> Result<Vec<CapturedReq>, Box<dyn std::error::Error>> {
        self.stop.store(true, Ordering::Release);
        self.handle.join().map_err(|_| "mock server panicked")??;
        let guard = self.seen.lock().map_err(|_| "seen lock poisoned")?;
        Ok(guard.clone())
    }
}

fn run_loop(
    stop_flag: Arc<AtomicBool>,
    queue_ref: Arc<Mutex<VecDeque<MockReply>>>,
    seen_ref: Arc<Mutex<Vec<CapturedReq>>>,
    tx: std::sync::mpsc::Sender<Result<String, String>>,
) -> Result<(), std::io::Error> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        drop(tx.send(Ok(format!("http://{addr}"))));
        while !stop_flag.load(Ordering::Acquire) {
            if let Ok(Ok((stream, _))) =
                tokio::time::timeout(Duration::from_millis(8), listener.accept()).await
            {
                handle_conn(stream, &queue_ref, &seen_ref)?;
            }
        }
        Ok(())
    })
}

fn handle_conn(
    stream: tokio::net::TcpStream,
    queue_ref: &Arc<Mutex<VecDeque<MockReply>>>,
    seen_ref: &Arc<Mutex<Vec<CapturedReq>>>,
) -> Result<(), std::io::Error> {
    let mut std_stream = stream.into_std()?;
    std_stream.set_nonblocking(false)?;
    std_stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let req = read_http(&mut std_stream)?;
    seen_ref
        .lock()
        .map_err(|_| std::io::Error::other("seen lock poisoned"))?
        .push(req);
    let next = queue_ref
        .lock()
        .map_err(|_| std::io::Error::other("queue lock poisoned"))?
        .pop_front();
    if let Some(MockReply::Json {
        status,
        body,
        extra_headers,
    }) = next
    {
        let raw = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        drop(std_stream.write_all(raw.as_bytes()));
        drop(std_stream.flush());
    }
    Ok(())
}

fn read_http(stream: &mut std::net::TcpStream) -> Result<CapturedReq, std::io::Error> {
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        head.extend_from_slice(&byte);
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let trimmed = val.trim().to_owned();
            if name.eq_ignore_ascii_case("content-length") {
                if let Ok(len) = trimmed.parse::<usize>() {
                    content_length = len;
                }
            }
            headers.push((name.trim().to_ascii_lowercase(), trimmed));
        }
    }
    let mut raw_body = vec![0_u8; content_length];
    if content_length > 0 {
        stream.read_exact(&mut raw_body)?;
    }
    Ok(CapturedReq {
        method,
        path,
        headers,
        raw_body,
    })
}

pub fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub fn instant(secs: i64) -> Result<UtcInstant, Box<dyn std::error::Error>> {
    Ok(UtcInstant::from_offset(
        OffsetDateTime::from_unix_timestamp(secs)?,
    )?)
}

pub fn clock() -> Result<FixedClock, Box<dyn std::error::Error>> {
    clock_at(FIXED_UNIX_SECS)
}

pub fn clock_at(secs: i64) -> Result<FixedClock, Box<dyn std::error::Error>> {
    Ok(FixedClock(instant(secs)?))
}

pub fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub fn cfg_with_bound(origin: &str, bound: Option<&str>) -> LsConfig {
    let _ = (
        ERR_ACCEPTED_EXCEEDS_REQUESTED,
        ERR_ACCOUNT_MISMATCH,
        ERR_INVALID_STATE_TRANSITION,
        ERR_RECONCILE_CONFLICT,
    );
    let mut cfg = LsConfig::new(origin, Secret::new("synth-ls-tok".to_owned()))
        .with_dry_run(false)
        .with_writes_verified(true)
        .with_allow_overseas(true)
        .with_us_venue(LsUsVenue::Nasdaq)
        .with_mac_address("AABBCCDDEEFF")
        .with_order_date(ORD_DT);
    if let Some(acct) = bound {
        cfg = cfg.with_bound_account(acct);
    }
    cfg
}

pub fn write_cfg(origin: &str) -> LsConfig {
    cfg_with_bound(origin, Some(ACCT_REF))
}

pub fn client(origin: &str) -> Result<LsOrderClient, Box<dyn std::error::Error>> {
    Ok(LsOrderClient::new(write_cfg(origin))?)
}

pub fn broker_and_client(
    origin: &str,
) -> Result<(Broker<ReadOnly>, LsOrderClient), Box<dyn std::error::Error>> {
    let broker = Broker::read_only(BrokerConfig::new().with_ls(write_cfg(origin)))?;
    let cli = LsOrderClient::new(write_cfg(origin))?;
    Ok((broker, cli))
}

pub fn ledger_with_gen(gen_id: u64) -> Result<PgFaithfulTestLedger, Box<dyn std::error::Error>> {
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(ACCT_REF, gen_id)?;
    Ok(ledger)
}

pub fn scope(market: Market) -> Scope {
    Scope {
        venue: Venue::Ls,
        account_ref: ACCT_REF.to_owned(),
        market,
        product: Product::Spot,
        mode: Mode::Paper,
        request_id: "req-ls-order".to_owned(),
    }
}

pub fn intent(symbol: &str, side: OrderSide, leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: "round-ls-01".to_owned(),
        account_id: ACCT_REF.to_owned(),
        strategy_run_id: "strat-ls".to_owned(),
        instrument_id: symbol.to_owned(),
        side,
        leg_seq,
    }
}

pub fn policy(
    sc: &Scope,
    max_notional: &str,
    ccy: &str,
    gen_id: u64,
) -> Result<PolicySnapshot, Box<dyn std::error::Error>> {
    Ok(PolicySnapshot {
        account_id: sc.account_ref.clone(),
        venue: Venue::Ls,
        market: sc.market,
        product: sc.product,
        mode: sc.mode,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        generation: gen_id,
        max_notional: Money::parse(max_notional, Currency::new(ccy)?)?,
        expires_at: instant(FIXED_UNIX_SECS + 600)?,
    })
}

pub fn order_approval(
    sc: &Scope,
    key: &IntentKey,
    req: &LsNewOrderRequest,
    ref_price: Option<&Price>,
    gen_id: u64,
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    Ok(ApprovalRecord {
        intent_key: key.clone(),
        fingerprint: ls_order_fingerprint(sc, key, req, ref_price)?,
        generation: gen_id,
        approval_ref: "appr-ls-order".to_owned(),
        approved_at: instant(FIXED_UNIX_SECS)?,
    })
}

pub fn cancel_approval(
    sc: &Scope,
    key: &IntentKey,
    req: &LsCancelOrderRequest,
    gen_id: u64,
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    Ok(ApprovalRecord {
        intent_key: key.clone(),
        fingerprint: ls_cancel_fingerprint(sc, key, req)?,
        generation: gen_id,
        approval_ref: "appr-ls-cancel".to_owned(),
        approved_at: instant(FIXED_UNIX_SECS)?,
    })
}

pub fn kr_limit_req(
    symbol: &str,
    qty: &str,
    px: &str,
) -> Result<LsNewOrderRequest, Box<dyn std::error::Error>> {
    Ok(LsNewOrderRequest {
        symbol: symbol.to_owned(),
        side: OrderSide::Buy,
        order_type: LsOrderType::Limit,
        quantity: Qty::parse(qty)?,
        price: Some(Price::parse(px, Currency::new("KRW")?)?),
        us_venue: None,
        ord_dt: None,
    })
}

pub fn us_limit_req(
    symbol: &str,
    qty: &str,
    px: &str,
    ord_dt: Option<&str>,
) -> Result<LsNewOrderRequest, Box<dyn std::error::Error>> {
    Ok(LsNewOrderRequest {
        symbol: symbol.to_owned(),
        side: OrderSide::Buy,
        order_type: LsOrderType::Limit,
        quantity: Qty::parse(qty)?,
        price: Some(Price::parse(px, Currency::new("USD")?)?),
        us_venue: Some(LsUsVenue::Nasdaq),
        ord_dt: ord_dt.map(str::to_owned),
    })
}

pub use crate::replies::{kr_page as t0425_page, us_page as cosaq_page};
