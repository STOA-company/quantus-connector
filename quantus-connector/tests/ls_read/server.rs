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
    Secret,
};
use quantus_connector::{
    AssetClass, Instrument, LsConfig, LsUsVenue, Market, Mode, Product, Scope, Venue,
};
use serde_json::Value;
use time::OffsetDateTime;
use tokio::net::TcpListener;

pub type TestResult = Result<(), Box<dyn std::error::Error>>;
pub const FIXED_UNIX_SECS: i64 = 1_763_769_600;
pub const ACCT_REF: &str = "12345678901";

const WRITE_TRS: &[&str] = &["CSPAT00601", "CSPAT00801", "COSAT00301"];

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

    pub fn is_write_call(&self) -> bool {
        self.header("tr_cd")
            .is_some_and(|tr| WRITE_TRS.contains(&tr))
            || self.path.contains("/order")
    }
}

#[derive(Clone)]
pub enum MockReply {
    Json {
        status: u16,
        body: String,
        extra_headers: String,
    },
    Redirect {
        location: String,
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

pub fn json_headers(
    status: u16,
    body: impl Into<String>,
    extra_headers: impl Into<String>,
) -> MockReply {
    MockReply::Json {
        status,
        body: body.into(),
        extra_headers: extra_headers.into(),
    }
}

pub fn us_page_done(body: impl Into<String>) -> MockReply {
    json_headers(200, body, "tr_cont: N\r\ntr_cont_key: \r\n")
}

pub fn us_page_cont(body: impl Into<String>, key: &str) -> MockReply {
    json_headers(200, body, format!("tr_cont: Y\r\ntr_cont_key: {key}\r\n"))
}

pub fn assert_zero_write_calls(seen: &[CapturedReq]) {
    let write_calls = seen.iter().filter(|req| req.is_write_call()).count();
    assert_eq!(write_calls, 0);
}

pub struct MockLsServer {
    pub origin: String,
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<CapturedReq>>>,
    handle: thread::JoinHandle<Result<(), std::io::Error>>,
}

impl MockLsServer {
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
            .map_err(|_| std::io::Error::other("mock ls startup closed"))?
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
        let listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
            Err(err) => {
                drop(tx.send(Err(err.to_string())));
                return Err(err);
            }
        };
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
    match next {
        Some(MockReply::Json {
            status,
            body,
            extra_headers,
        }) => {
            let raw = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            drop(std_stream.write_all(raw.as_bytes()));
            drop(std_stream.flush());
        }
        Some(MockReply::Redirect { location }) => {
            let raw = format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            drop(std_stream.write_all(raw.as_bytes()));
            drop(std_stream.flush());
        }
        Some(MockReply::DropTcp) | None => {}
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

pub fn fixed_clock() -> Result<FixedClock, Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(FIXED_UNIX_SECS)?;
    Ok(FixedClock(UtcInstant::from_offset(dt)?))
}

pub fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub fn kr_scope() -> Scope {
    Scope {
        venue: Venue::Ls,
        account_ref: ACCT_REF.to_owned(),
        market: Market::Kr,
        product: Product::Spot,
        mode: Mode::Paper,
        request_id: "req-ls-kr-read".to_owned(),
    }
}

pub fn us_scope() -> Scope {
    Scope {
        venue: Venue::Ls,
        account_ref: ACCT_REF.to_owned(),
        market: Market::Us,
        product: Product::Spot,
        mode: Mode::Paper,
        request_id: "req-ls-us-read".to_owned(),
    }
}

pub fn ls_cfg(origin: &str) -> LsConfig {
    LsConfig::new(origin, Secret::new("synth-ls-tok".to_owned()))
        .with_allow_overseas(true)
        .with_us_venue(LsUsVenue::Nasdaq)
        .with_bound_account(ACCT_REF)
        .with_mac_address("AABBCCDDEEFF")
        .with_order_date("20261127")
}

pub fn kr_instrument(symbol: &str) -> Result<Instrument, Box<dyn std::error::Error>> {
    Ok(Instrument {
        asset_class: AssetClass::Equity,
        product: Product::Spot,
        market: Market::Kr,
        symbol: symbol.to_owned(),
        exchange: "KRX".to_owned(),
        currency: qb_types::Currency::new("KRW")?,
    })
}

pub fn us_instrument(symbol: &str) -> Result<Instrument, Box<dyn std::error::Error>> {
    Ok(Instrument {
        asset_class: AssetClass::Equity,
        product: Product::Spot,
        market: Market::Us,
        symbol: symbol.to_owned(),
        exchange: "NASDAQ".to_owned(),
        currency: qb_types::Currency::new("USD")?,
    })
}
