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

use hmac::{Hmac, Mac};
use sha2::Sha256;
use tokio::net::TcpListener;

type HmacSha256 = Hmac<Sha256>;

pub const TEST_KEY: &str = "synth-binance-order-api-key";
pub const TEST_SECRET: &str = "synth-binance-order-hmac-secret";
pub const FIXED_UNIX_SECS: i64 = 1_763_769_600;

#[derive(Debug, Clone)]
pub struct CapturedReq {
    pub method: String,
    pub path: String,
    pub query_pairs: Vec<(String, String)>,
    pub api_key_valid: bool,
    pub sig_valid: bool,
}

impl CapturedReq {
    pub fn param(&self, key: &str) -> Option<&str> {
        self.query_pairs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Clone)]
pub enum MockReply {
    Json { status: u16, body: String },
    DropTcp,
}

pub fn json_ok(body: impl Into<String>) -> MockReply {
    MockReply::Json {
        status: 200,
        body: body.into(),
    }
}

pub fn json_status(status: u16, body: impl Into<String>) -> MockReply {
    MockReply::Json {
        status,
        body: body.into(),
    }
}

pub struct MockBinanceOrderServer {
    pub origin: String,
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<CapturedReq>>>,
    handle: thread::JoinHandle<Result<(), std::io::Error>>,
}

impl MockBinanceOrderServer {
    pub fn start(replies: Vec<MockReply>) -> Result<Self, std::io::Error> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
        let queue_ref = Arc::clone(&queue);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_ref = Arc::clone(&seen);
        let (addr_tx, addr_rx) = std::sync::mpsc::channel::<Result<String, String>>();
        let handle = thread::spawn(move || run_server(stop_flag, queue_ref, seen_ref, addr_tx));
        let origin = addr_rx
            .recv()
            .map_err(|_| std::io::Error::other("server startup closed"))?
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

fn run_server(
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
    let req = read_http_req(&mut std_stream)?;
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
    if let Some(MockReply::Json { status, body }) = next {
        let raw = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        drop(std_stream.write_all(raw.as_bytes()));
        drop(std_stream.flush());
    }
    Ok(())
}

fn read_http_req(stream: &mut std::net::TcpStream) -> Result<CapturedReq, std::io::Error> {
    let mut header_bytes = Vec::new();
    let mut byte = [0_u8; 1];
    while !header_bytes.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        header_bytes.extend_from_slice(&byte);
    }
    let text = String::from_utf8_lossy(&header_bytes).into_owned();
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let (path, raw_query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (target, String::new()),
    };
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), val.trim().to_owned()));
        }
    }
    let query_pairs = parse_query(&raw_query);
    let api_key_valid = headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("x-mbx-apikey") && v == TEST_KEY);
    let sig_valid = verify_hmac(&raw_query);
    Ok(CapturedReq {
        method,
        path,
        query_pairs,
        api_key_valid,
        sig_valid,
    })
}

fn parse_query(raw: &str) -> Vec<(String, String)> {
    if raw.is_empty() {
        return Vec::new();
    }
    raw.split('&')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

fn verify_hmac(raw_query: &str) -> bool {
    let mut unsigned_parts = Vec::new();
    let mut sig = None;
    for pair in raw_query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == "signature" {
                sig = Some(v);
            } else {
                unsigned_parts.push(pair);
            }
        }
    }
    let Some(received) = sig else {
        return false;
    };
    let unsigned = unsigned_parts.join("&");
    let Ok(mut mac) = HmacSha256::new_from_slice(TEST_SECRET.as_bytes()) else {
        return false;
    };
    mac.update(unsigned.as_bytes());
    hex::encode(mac.finalize().into_bytes()) == received
}
