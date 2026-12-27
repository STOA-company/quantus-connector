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
    Currency, Secret,
};
use quantus_connector::{
    AssetClass, Instrument, Market, Mode, NhConfig, NhCredentials, Product, Scope, Venue,
};
use serde::{de::DeserializeOwned, Serialize};
use time::OffsetDateTime;
use tokio::net::TcpListener;

pub type TestResult = Result<(), Box<dyn std::error::Error>>;

pub const FIXED_UNIX_SECS: i64 = 1_763_769_600;
pub const TEST_APP_KEY: &str = "synth-nh-app-key-9001";
pub const TEST_APP_SECRET: &str = "synth-nh-app-secret-9002";
pub const TEST_TOKEN: &str = "synth-nh-access-token-9003";
pub const TEST_ACCOUNT_NO: &str = "12345678901";
pub const TEST_ACCOUNT_REF: &str = "acct-nh-demo-01";

#[derive(Debug, Clone)]
pub struct CapturedReq {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl CapturedReq {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn parse_body<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        serde_json::from_slice(&self.body)
    }
}

#[derive(Clone)]
pub enum MockReply {
    Json {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
    Redirect {
        status: u16,
        location: String,
    },
    DropTcp,
}

pub fn json_ok(body: impl Into<String>) -> MockReply {
    MockReply::Json {
        status: 200,
        headers: Vec::new(),
        body: body.into(),
    }
}

pub fn json_reply<T: Serialize>(status: u16, value: &T) -> Result<MockReply, serde_json::Error> {
    Ok(MockReply::Json {
        status,
        headers: Vec::new(),
        body: serde_json::to_string(value)?,
    })
}

pub fn json_paged<T: Serialize>(
    value: &T,
    cts_flag: &str,
    cts: Option<&str>,
) -> Result<MockReply, serde_json::Error> {
    let mut headers = vec![("cts_flag".to_owned(), cts_flag.to_owned())];
    if let Some(cursor) = cts {
        headers.push(("cts".to_owned(), cursor.to_owned()));
    }
    Ok(MockReply::Json {
        status: 200,
        headers,
        body: serde_json::to_string(value)?,
    })
}

pub struct MockLoopbackServer {
    pub origin: String,
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<CapturedReq>>>,
    handle: thread::JoinHandle<Result<(), std::io::Error>>,
}

impl MockLoopbackServer {
    pub fn start(initial: Vec<MockReply>) -> Result<Self, std::io::Error> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let queue = Arc::new(Mutex::new(VecDeque::from(initial)));
        let queue_ref = Arc::clone(&queue);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_ref = Arc::clone(&seen);
        let (addr_tx, addr_rx) = std::sync::mpsc::channel::<Result<String, String>>();

        let handle = thread::spawn(move || -> Result<(), std::io::Error> {
            run_server_loop(stop_flag, queue_ref, seen_ref, addr_tx)
        });
        let origin = addr_rx
            .recv()
            .map_err(|_| std::io::Error::other("server startup channel closed"))?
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

fn run_server_loop(
    stop_flag: Arc<AtomicBool>,
    queue_ref: Arc<Mutex<VecDeque<MockReply>>>,
    seen_ref: Arc<Mutex<Vec<CapturedReq>>>,
    addr_tx: std::sync::mpsc::Sender<Result<String, String>>,
) -> Result<(), std::io::Error> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(listener) => listener,
            Err(err) => {
                drop(addr_tx.send(Err(err.to_string())));
                return Err(err);
            }
        };
        let addr = listener.local_addr()?;
        drop(addr_tx.send(Ok(format!("http://{addr}"))));
        while !stop_flag.load(Ordering::Acquire) {
            if let Ok(Ok((stream, _))) =
                tokio::time::timeout(Duration::from_millis(10), listener.accept()).await
            {
                handle_connection(stream, &queue_ref, &seen_ref)?;
            }
        }
        Ok(())
    })
}

fn handle_connection(
    stream: tokio::net::TcpStream,
    queue_ref: &Arc<Mutex<VecDeque<MockReply>>>,
    seen_ref: &Arc<Mutex<Vec<CapturedReq>>>,
) -> Result<(), std::io::Error> {
    let mut std_stream = stream.into_std()?;
    std_stream.set_nonblocking(false)?;
    std_stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let req = read_http_request(&mut std_stream)?;
    {
        let mut guard = seen_ref
            .lock()
            .map_err(|_| std::io::Error::other("seen lock poisoned"))?;
        guard.push(req);
    }
    let next = {
        let mut q = queue_ref
            .lock()
            .map_err(|_| std::io::Error::other("queue lock poisoned"))?;
        q.pop_front()
    };
    match next {
        Some(MockReply::Json {
            status,
            headers,
            body,
        }) => {
            let mut extra = String::new();
            for (k, v) in headers {
                extra.push_str(&format!("{k}: {v}\r\n"));
            }
            let raw = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            drop(std_stream.write_all(raw.as_bytes()));
            drop(std_stream.flush());
        }
        Some(MockReply::Redirect { status, location }) => {
            let raw = format!(
                "HTTP/1.1 {status} Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            drop(std_stream.write_all(raw.as_bytes()));
            drop(std_stream.flush());
        }
        Some(MockReply::DropTcp) | None => {}
    }
    Ok(())
}

fn read_http_request(stream: &mut std::net::TcpStream) -> Result<CapturedReq, std::io::Error> {
    let mut header_bytes = Vec::new();
    let mut byte = [0_u8; 1];
    while !header_bytes.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        header_bytes.extend_from_slice(&byte);
    }
    let header_text = String::from_utf8_lossy(&header_bytes).into_owned();
    let mut lines = header_text.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let trimmed = value.trim().to_owned();
            if name.eq_ignore_ascii_case("content-length") {
                if let Ok(len) = trimmed.parse::<usize>() {
                    content_length = len;
                }
            }
            headers.push((name.trim().to_owned(), trimmed));
        }
    }
    let mut body = vec![0_u8; content_length];
    if content_length > 0 {
        stream.read_exact(&mut body)?;
    }
    Ok(CapturedReq {
        method,
        path,
        headers,
        body,
    })
}

pub fn instant_at(unix_secs: i64) -> Result<UtcInstant, Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(unix_secs)?;
    Ok(UtcInstant::from_offset(dt)?)
}

pub fn fixed_clock() -> Result<(FixedClock, UtcInstant), Box<dyn std::error::Error>> {
    let instant = instant_at(FIXED_UNIX_SECS)?;
    Ok((FixedClock(instant), instant))
}

pub fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub fn nh_creds(expires_at: Option<UtcInstant>) -> NhCredentials {
    let creds = NhCredentials::new(
        Secret::new(TEST_APP_KEY.to_owned()),
        Secret::new(TEST_TOKEN.to_owned()),
    );
    match expires_at {
        Some(ts) => creds.with_expires_at(ts),
        None => creds,
    }
}

pub fn nh_config(origin: &str) -> Result<NhConfig, Box<dyn std::error::Error>> {
    let exp = instant_at(FIXED_UNIX_SECS + 3_600)?;
    Ok(NhConfig::new(
        origin,
        Secret::new(TEST_ACCOUNT_NO.to_owned()),
        nh_creds(Some(exp)),
    )
    .with_bound_account_ref(TEST_ACCOUNT_REF))
}

pub fn nh_scope(market: Market, mode: Mode) -> Scope {
    nh_scope_for(TEST_ACCOUNT_REF, market, mode)
}

pub fn nh_scope_for(account_ref: &str, market: Market, mode: Mode) -> Scope {
    Scope {
        venue: Venue::Nh,
        account_ref: account_ref.to_owned(),
        market,
        product: Product::Spot,
        mode,
        request_id: "req-nh-read-001".to_owned(),
    }
}

pub fn kr_instrument(symbol: &str) -> Result<Instrument, Box<dyn std::error::Error>> {
    Ok(Instrument {
        asset_class: AssetClass::Equity,
        product: Product::Spot,
        market: Market::Kr,
        symbol: symbol.to_owned(),
        exchange: "KRX".to_owned(),
        currency: Currency::new("KRW")?,
    })
}

pub fn us_instrument(symbol: &str) -> Result<Instrument, Box<dyn std::error::Error>> {
    Ok(Instrument {
        asset_class: AssetClass::Equity,
        product: Product::Spot,
        market: Market::Us,
        symbol: symbol.to_owned(),
        exchange: "NAS".to_owned(),
        currency: Currency::new("USD")?,
    })
}

pub fn expect_known<T>(
    obs: qb_types::Observed<T>,
    label: &str,
) -> Result<T, Box<dyn std::error::Error>> {
    match obs {
        qb_types::Observed::Known(val) => Ok(val),
        qb_types::Observed::Unknown { reason } => {
            Err(format!("expected Known {label}, got Unknown({reason})").into())
        }
    }
}
