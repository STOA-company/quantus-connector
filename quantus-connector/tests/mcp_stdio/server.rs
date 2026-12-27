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
    BinanceConfig, BinanceCredentials, BybitConfig, BybitCredentials, DbfiConfig, McpPolicyError,
    McpPolicyPort, McpPolicySnapshot, McpServer, OkxAuthProfile, OkxConfig, OkxOAuthCredentials,
    TossConfig, TossCredentials, TossEnv, Venue,
};
use serde_json::Value;
use time::OffsetDateTime;
use tokio::net::TcpListener;

pub type TestResult = Result<(), Box<dyn std::error::Error>>;

pub const FIXED_UNIX_SECS: i64 = 1_763_769_600;
pub const ALLOWED_ACCT: &str = "acct-mcp-demo-01";

#[derive(Debug, Clone)]
pub struct CapturedReq {
    pub method: String,
    pub path: String,
    pub raw_query: String,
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

    pub fn seen_count(&self) -> Result<usize, Box<dyn std::error::Error>> {
        let guard = self.seen.lock().map_err(|_| "seen lock poisoned")?;
        Ok(guard.len())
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
    let target = parts.next().unwrap_or_default().to_owned();
    let (path, raw_query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (target, String::new()),
    };
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                if let Ok(len) = value.trim().parse::<usize>() {
                    content_length = len;
                }
            }
        }
    }
    let mut raw_body = vec![0_u8; content_length];
    if content_length > 0 {
        stream.read_exact(&mut raw_body)?;
    }
    Ok(CapturedReq {
        method,
        path,
        raw_query,
    })
}

#[derive(Clone)]
pub struct MutablePolicy {
    state: Arc<Mutex<Result<McpPolicySnapshot, McpPolicyError>>>,
}

impl MutablePolicy {
    pub fn new(snapshot: McpPolicySnapshot) -> Self {
        Self {
            state: Arc::new(Mutex::new(Ok(snapshot))),
        }
    }

    pub fn set(&self, next: Result<McpPolicySnapshot, McpPolicyError>) -> Result<(), &'static str> {
        let mut guard = self.state.lock().map_err(|_| "policy lock poisoned")?;
        *guard = next;
        Ok(())
    }
}

impl McpPolicyPort for MutablePolicy {
    fn current_policy(&self) -> Result<McpPolicySnapshot, McpPolicyError> {
        let guard = self
            .state
            .lock()
            .map_err(|_| McpPolicyError::unavailable("policy_lock_poisoned"))?;
        guard.clone()
    }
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

pub fn all_venues_policy() -> Result<McpPolicySnapshot, Box<dyn std::error::Error>> {
    Ok(McpPolicySnapshot {
        allowed_venues: vec![
            Venue::Dbfi,
            Venue::Binance,
            Venue::Okx,
            Venue::Kis,
            Venue::Grvt,
            Venue::Bybit,
            Venue::Kiwoom,
            Venue::Toss,
        ],
        allowed_account_refs: vec![ALLOWED_ACCT.to_owned()],
        revoked: false,
        expires_at: Some(instant_at(FIXED_UNIX_SECS + 3600)?),
        policy_generation: 7,
    })
}

pub fn dbfi_cfg(origin: &str) -> DbfiConfig {
    DbfiConfig::new(origin).with_access_token(Secret::new("synth-dbfi-tok".to_owned()))
}

pub fn binance_cfg(spot_origin: &str) -> BinanceConfig {
    let creds = BinanceCredentials::new(
        Secret::new("synth-binance-key".to_owned()),
        Secret::new("synth-binance-sec".to_owned()),
    );
    BinanceConfig::new(creds).with_spot_base_url(spot_origin)
}

pub fn okx_cfg(origin: &str) -> OkxConfig {
    let profile = OkxAuthProfile::OAuth(OkxOAuthCredentials::new(Secret::new(
        "synth-okx-oauth".to_owned(),
    )));
    OkxConfig::new(origin, profile)
}

pub fn toss_cfg(origin: &str, allow_us_pilot: bool) -> TossConfig {
    let creds = TossCredentials::new(Secret::new("synth-toss-tok".to_owned()));
    TossConfig::new(TossEnv::Mock, origin, creds, 7).with_allow_us_pilot(allow_us_pilot)
}

pub fn bybit_cfg(origin: &str) -> BybitConfig {
    let creds = BybitCredentials::new(
        Secret::new("synth-bybit-key".to_owned()),
        Secret::new("synth-bybit-sec".to_owned()),
    );
    BybitConfig::new(origin, creds)
}

pub fn send_rpc<P: McpPolicyPort>(
    rt: &tokio::runtime::Runtime,
    server: &McpServer<P>,
    clock: &FixedClock,
    req: &Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    let encoded = req.to_string();
    let reply = rt
        .block_on(server.handle_jsonrpc_line(&encoded, clock, deadline()?))
        .ok_or("expected JSON-RPC response line")?;
    Ok(serde_json::from_str(&reply)?)
}

pub fn ptr<'a>(value: &'a Value, path: &str) -> Result<&'a Value, String> {
    value
        .pointer(path)
        .ok_or_else(|| format!("missing json pointer {path} in {value}"))
}
