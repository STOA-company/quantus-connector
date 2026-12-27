use std::{
    collections::VecDeque,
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
    AssetClass, Instrument, KiwoomConfig, KiwoomCredentials, KiwoomEnv, KiwoomPositionQueryType,
    KiwoomUsVenue, Market, Mode, Product, Scope, Venue,
};
use serde::Serialize;
use time::OffsetDateTime;
use tokio::net::{TcpListener, TcpStream};

pub(crate) type TestResult = Result<(), Box<dyn std::error::Error>>;

pub(crate) const TEST_TOKEN: &str = "synth-kiwoom-read-token-001";
pub(crate) const TEST_APP_KEY: &str = "synth-kiwoom-read-appkey";
pub(crate) const TEST_SECRET_KEY: &str = "synth-kiwoom-read-secretkey";
// 2024-11-06 23:31:00 UTC => 2024-11-07 08:31:00 KST (6m13s before 20241107083713 KST)
pub(crate) const FRESH_UNIX_SECS: i64 = 1_730_935_860;

#[derive(Debug, Clone)]
pub(crate) struct CapturedHttp {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl CapturedHttp {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Clone)]
pub(crate) enum MockReply {
    Raw(Vec<u8>),
    DropTcp,
}

pub(crate) fn json_reply<T: Serialize>(
    status: u16,
    payload: &T,
    extra_headers: &str,
) -> Result<MockReply, Box<dyn std::error::Error>> {
    let body = serde_json::to_string(payload)?;
    Ok(raw_json_reply(status, &body, extra_headers))
}

pub(crate) fn raw_json_reply(status: u16, body: &str, extra_headers: &str) -> MockReply {
    let raw = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json; charset=utf-8\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    MockReply::Raw(raw.into_bytes())
}

pub(crate) struct KiwoomLoopbackServer {
    pub(crate) origin: String,
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<CapturedHttp>>>,
    handle: thread::JoinHandle<Result<(), std::io::Error>>,
}

impl KiwoomLoopbackServer {
    pub(crate) fn start(replies: Vec<MockReply>) -> Result<Self, Box<dyn std::error::Error>> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_ref = Arc::clone(&seen);
        let (addr_tx, addr_rx) = std::sync::mpsc::channel::<Result<String, std::io::Error>>();

        let handle = thread::spawn(move || -> Result<(), std::io::Error> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(async move {
                let listener = match TcpListener::bind("127.0.0.1:0").await {
                    Ok(l) => l,
                    Err(err) => {
                        drop(addr_tx.send(Err(err)));
                        return Ok(());
                    }
                };
                let addr = listener.local_addr()?;
                drop(addr_tx.send(Ok(format!("http://{addr}"))));
                let mut queue = VecDeque::from(replies);

                while !stop_flag.load(Ordering::Acquire) {
                    match tokio::time::timeout(Duration::from_millis(5), listener.accept()).await {
                        Ok(Ok((stream, _))) => {
                            let req = read_http_request(&stream).await?;
                            if let Ok(mut guard) = seen_ref.lock() {
                                guard.push(req);
                            }
                            if let Some(reply) = queue.pop_front() {
                                match reply {
                                    MockReply::Raw(bytes) => {
                                        drop(write_all_async(&stream, &bytes).await);
                                    }
                                    MockReply::DropTcp => {}
                                }
                            }
                        }
                        Ok(Err(err)) => return Err(err),
                        Err(_) => {}
                    }
                }
                Ok(())
            })
        });
        let origin = addr_rx.recv().map_err(|_| "server failed to start")??;
        Ok(Self {
            origin,
            stop,
            seen,
            handle,
        })
    }

    pub(crate) fn finish(self) -> Result<Vec<CapturedHttp>, Box<dyn std::error::Error>> {
        self.stop.store(true, Ordering::Release);
        self.handle.join().map_err(|_| "server thread panicked")??;
        let guard = self.seen.lock().map_err(|_| "seen lock poisoned")?;
        Ok(guard.clone())
    }
}

async fn read_http_request(stream: &TcpStream) -> Result<CapturedHttp, std::io::Error> {
    let mut buf = Vec::new();
    let mut tmp = [0_u8; 4096];
    let header_end = loop {
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
        stream.readable().await?;
        match stream.try_read(&mut tmp) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "eof before headers",
                ));
            }
            Ok(n) => {
                if let Some(slice) = tmp.get(..n) {
                    buf.extend_from_slice(slice);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(err) => return Err(err),
        }
    };
    let head_bytes = buf.get(..header_end).unwrap_or_default();
    let head_text = String::from_utf8_lossy(head_bytes).into_owned();
    let mut lines = head_text.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    let mut content_len = 0usize;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let trimmed = val.trim().to_owned();
            if name.eq_ignore_ascii_case("content-length") {
                if let Ok(len) = trimmed.parse::<usize>() {
                    content_len = len;
                }
            }
            headers.push((name.trim().to_ascii_lowercase(), trimmed));
        }
    }
    let body_start = header_end + 4;
    while buf.len() < body_start + content_len {
        stream.readable().await?;
        match stream.try_read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(slice) = tmp.get(..n) {
                    buf.extend_from_slice(slice);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(err) => return Err(err),
        }
    }
    let body = buf
        .get(body_start..body_start + content_len)
        .unwrap_or_default()
        .to_vec();
    Ok(CapturedHttp {
        method,
        path,
        headers,
        body,
    })
}

async fn write_all_async(stream: &TcpStream, data: &[u8]) -> Result<(), std::io::Error> {
    let mut offset = 0usize;
    while offset < data.len() {
        stream.writable().await?;
        let remaining = data.get(offset..).unwrap_or_default();
        match stream.try_write(remaining) {
            Ok(0) => break,
            Ok(n) => offset += n,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

pub(crate) fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub(crate) fn clock_at(unix_secs: i64) -> Result<FixedClock, Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(unix_secs)?;
    Ok(FixedClock(UtcInstant::from_offset(dt)?))
}

pub(crate) fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub(crate) fn scope(market: Market, mode: Mode) -> Scope {
    Scope {
        venue: Venue::Kiwoom,
        account_ref: "acct-kiwoom-read-01".to_owned(),
        market,
        product: Product::Spot,
        mode,
        request_id: "req-kiwoom-read-01".to_owned(),
    }
}

pub(crate) fn kr_instrument(symbol: &str) -> Result<Instrument, Box<dyn std::error::Error>> {
    Ok(Instrument {
        asset_class: AssetClass::Equity,
        product: Product::Spot,
        market: Market::Kr,
        symbol: symbol.to_owned(),
        exchange: "KRX".to_owned(),
        currency: Currency::new("KRW")?,
    })
}

pub(crate) fn us_instrument(
    symbol: &str,
    exchange: &str,
) -> Result<Instrument, Box<dyn std::error::Error>> {
    Ok(Instrument {
        asset_class: AssetClass::Equity,
        product: Product::Spot,
        market: Market::Us,
        symbol: symbol.to_owned(),
        exchange: exchange.to_owned(),
        currency: Currency::new("USD")?,
    })
}

pub(crate) fn mock_config(origin: &str, expires_dt: Option<&str>) -> KiwoomConfig {
    let mut creds = KiwoomCredentials::new(
        Secret::new(TEST_TOKEN.to_owned()),
        Secret::new(TEST_APP_KEY.to_owned()),
    );
    if let Some(dt) = expires_dt {
        creds = creds.with_expires_dt(dt);
    }
    KiwoomConfig::new(KiwoomEnv::Mock, origin, creds)
        .with_us_venue(KiwoomUsVenue::Nasdaq)
        .with_position_query_type(KiwoomPositionQueryType::Aggregated)
}
