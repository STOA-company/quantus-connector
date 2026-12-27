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
    Secret,
};
use quantus_connector::{
    KiwoomConfig, KiwoomCredentials, KiwoomEnv, KiwoomUsVenue, Market, Mode, Product, Scope, Venue,
};
use serde::Serialize;
use time::OffsetDateTime;
use tokio::net::{TcpListener, TcpStream};

pub(crate) type TestResult = Result<(), Box<dyn std::error::Error>>;

pub(crate) const TEST_TOKEN: &str = "synth-kiwoom-rec-token-01";
pub(crate) const TEST_APP_KEY: &str = "synth-kiwoom-rec-appkey";
// 2026-09-26 16:00:00 UTC => 2026-09-27 01:00:00 KST (verifies KST date 20260927, not UTC 20260926!)
pub(crate) const FIXED_UNIX_SECS: i64 = 1_790_438_400;

#[derive(Debug, Clone)]
pub(crate) struct CapturedHttp {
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
    let raw = format!(
        "HTTP/1.1 {status} OK\r\nContent-Type: application/json; charset=utf-8\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    Ok(MockReply::Raw(raw.into_bytes()))
}

pub(crate) struct ReconcileLoopbackServer {
    pub(crate) origin: String,
    stop: Arc<AtomicBool>,
    queue: Arc<Mutex<VecDeque<MockReply>>>,
    seen: Arc<Mutex<Vec<CapturedHttp>>>,
    handle: thread::JoinHandle<Result<(), std::io::Error>>,
}

impl ReconcileLoopbackServer {
    pub(crate) fn start(replies: Vec<MockReply>) -> Result<Self, Box<dyn std::error::Error>> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
        let queue_ref = Arc::clone(&queue);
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

                while !stop_flag.load(Ordering::Acquire) {
                    match tokio::time::timeout(Duration::from_millis(5), listener.accept()).await {
                        Ok(Ok((stream, _))) => {
                            let req = read_http_request(&stream).await?;
                            if let Ok(mut guard) = seen_ref.lock() {
                                guard.push(req);
                            }
                            let next = queue_ref.lock().ok().and_then(|mut q| q.pop_front());
                            if let Some(reply) = next {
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
            queue,
            seen,
            handle,
        })
    }

    pub(crate) fn enqueue(
        &self,
        replies: Vec<MockReply>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut q = self.queue.lock().map_err(|_| "queue lock poisoned")?;
        q.extend(replies);
        Ok(())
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
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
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
    let head_text = String::from_utf8_lossy(buf.get(..header_end).unwrap_or_default()).into_owned();
    let mut lines = head_text.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let mut parts = first.split_whitespace();
    let _method = parts.next().unwrap_or_default();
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

pub(crate) fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub(crate) fn fixed_clock() -> Result<(FixedClock, UtcInstant), Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(FIXED_UNIX_SECS)?;
    let instant = UtcInstant::from_offset(dt)?;
    Ok((FixedClock(instant), instant))
}

pub(crate) fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub(crate) fn scope(account: &str, market: Market) -> Scope {
    Scope {
        venue: Venue::Kiwoom,
        account_ref: account.to_owned(),
        market,
        product: Product::Spot,
        mode: Mode::Paper,
        request_id: "req-kiwoom-rec-01".to_owned(),
    }
}

pub(crate) fn config(origin: &str) -> KiwoomConfig {
    let creds = KiwoomCredentials::new(
        Secret::new(TEST_TOKEN.to_owned()),
        Secret::new(TEST_APP_KEY.to_owned()),
    )
    .with_expires_dt("20260927090000");
    KiwoomConfig::new(KiwoomEnv::Mock, origin, creds).with_us_venue(KiwoomUsVenue::Nasdaq)
}
