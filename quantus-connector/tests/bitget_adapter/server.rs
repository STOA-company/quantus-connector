//! Minimal `127.0.0.1` loopback HTTP/1.1 mock server verifying Bitget HMAC-SHA256 Base64 signatures.
use std::{
    collections::VecDeque,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine};
use hmac::{Hmac, Mac};
use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Money, Secret,
};
use quantus_connector::{
    ApprovalRecord, BitgetConfig, BitgetCredentials, IntentKey, Market, Mode, OrderSide,
    PayloadFingerprint, PolicySnapshot, Product, Scope, Venue,
};
use sha2::Sha256;
use time::OffsetDateTime;

type HmacSha256 = Hmac<Sha256>;
pub type TestResult = Result<(), Box<dyn std::error::Error>>;

pub const TEST_KEY: &str = "synth-bitget-key";
pub const TEST_SECRET: &str = "synth-bitget-secret";
pub const TEST_PASSPHRASE: &str = "synth-bitget-passphrase";
pub const FIXED_UNIX_SECS: i64 = 1_760_000_000;

#[derive(Debug, Clone)]
pub struct CapturedReq {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub raw_body: Vec<u8>,
    pub sig_valid: bool,
}

impl CapturedReq {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn body_text(&self) -> Result<&str, Box<dyn std::error::Error>> {
        Ok(std::str::from_utf8(&self.raw_body)?)
    }

    pub fn body_json(&self) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        Ok(serde_json::from_slice(&self.raw_body)?)
    }
}

#[derive(Clone)]
pub enum MockReply {
    Raw {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
    DropTcp,
}

pub fn json_ok(data_json: &str) -> MockReply {
    MockReply::Raw {
        status: 200,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: format!(
            "{{\"code\":\"00000\",\"msg\":\"success\",\"requestTime\":1760000000000,\"data\":{data_json}}}"
        ),
    }
}

pub fn json_raw(status: u16, body: impl Into<String>) -> MockReply {
    MockReply::Raw {
        status,
        headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
        body: body.into(),
    }
}

pub fn err_code(status: u16, code: &str, msg: &str) -> MockReply {
    json_raw(
        status,
        format!(
            "{{\"code\":\"{code}\",\"msg\":\"{msg}\",\"requestTime\":1760000000000,\"data\":null}}"
        ),
    )
}

pub fn reply_429(headers: Vec<(&str, &str)>, body: impl Into<String>) -> MockReply {
    let mut hdrs: Vec<(String, String)> = headers
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    if !hdrs
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("content-type"))
    {
        hdrs.push(("Content-Type".to_owned(), "application/json".to_owned()));
    }
    MockReply::Raw {
        status: 429,
        headers: hdrs,
        body: body.into(),
    }
}

pub struct MockBitgetServer {
    pub origin: String,
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<CapturedReq>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockBitgetServer {
    pub fn start(replies: Vec<MockReply>) -> Result<Self, Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let origin = format!("http://{addr}");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_ref = Arc::clone(&stop);
        let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_ref = Arc::clone(&seen);
        let handle = thread::spawn(move || {
            serve_loop(listener, stop_ref, queue, seen_ref);
        });
        Ok(Self {
            origin,
            stop,
            seen,
            handle: Some(handle),
        })
    }

    pub fn requests(&self) -> Result<Vec<CapturedReq>, Box<dyn std::error::Error>> {
        let guard = self
            .seen
            .lock()
            .map_err(|_| std::io::Error::other("seen lock poisoned"))?;
        Ok(guard.clone())
    }
}

impl Drop for MockBitgetServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            drop(handle.join());
        }
    }
}

fn serve_loop(
    listener: TcpListener,
    stop: Arc<AtomicBool>,
    queue: Arc<Mutex<VecDeque<MockReply>>>,
    seen: Arc<Mutex<Vec<CapturedReq>>>,
) {
    while !stop.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                drop(stream.set_nonblocking(false));
                drop(stream.set_read_timeout(Some(Duration::from_secs(2))));
                drop(stream.set_write_timeout(Some(Duration::from_secs(2))));
                if let Some(req) = read_http_request(&mut stream) {
                    if let Ok(mut guard) = seen.lock() {
                        guard.push(req);
                    }
                    let reply = queue
                        .lock()
                        .ok()
                        .and_then(|mut q| q.pop_front())
                        .unwrap_or_else(|| err_code(500, "99999", "unexpected_request"));
                    write_reply(&mut stream, reply);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::yield_now();
            }
            Err(_) => break,
        }
    }
}

fn read_http_request(stream: &mut TcpStream) -> Option<CapturedReq> {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(chunk.get(..n)?);
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            break pos;
        }
    };
    let head_bytes = buf.get(..header_end)?;
    let head_str = std::str::from_utf8(head_bytes).ok()?;
    let mut lines = head_str.split("\r\n");
    let first_line = lines.next()?;
    let mut parts = first_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let target = parts.next()?.to_owned();
    let mut headers = Vec::new();
    let mut content_len = 0_usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_owned();
            let val = v.trim().to_owned();
            if key.eq_ignore_ascii_case("content-length") {
                content_len = val.parse::<usize>().ok()?;
            }
            headers.push((key, val));
        }
    }
    let body_start = header_end.checked_add(4)?;
    while buf.len() < body_start.checked_add(content_len)? {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(chunk.get(..n)?);
    }
    let body_end = body_start.checked_add(content_len)?;
    let raw_body = buf.get(body_start..body_end)?.to_vec();
    let sig_valid = verify_bitget_signature(&method, &target, &headers, &raw_body);
    Some(CapturedReq {
        method,
        target,
        headers,
        raw_body,
        sig_valid,
    })
}

fn verify_bitget_signature(
    method: &str,
    target: &str,
    headers: &[(String, String)],
    raw_body: &[u8],
) -> bool {
    let find = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };
    let (Some(key), Some(ts), Some(sig), Some(pass)) = (
        find("access-key"),
        find("access-timestamp"),
        find("access-sign"),
        find("access-passphrase"),
    ) else {
        return false;
    };
    if key != TEST_KEY || pass != TEST_PASSPHRASE {
        return false;
    }
    let Ok(mut mac) = HmacSha256::new_from_slice(TEST_SECRET.as_bytes()) else {
        return false;
    };
    mac.update(ts.as_bytes());
    mac.update(method.to_ascii_uppercase().as_bytes());
    mac.update(target.as_bytes());
    mac.update(raw_body);
    let expected = BASE64_STANDARD.encode(mac.finalize().into_bytes());
    expected == sig
}

fn write_reply(stream: &mut TcpStream, reply: MockReply) {
    match reply {
        MockReply::DropTcp => {
            drop(stream.shutdown(std::net::Shutdown::Both));
        }
        MockReply::Raw {
            status,
            headers,
            body,
        } => {
            let reason = match status {
                200 => "OK",
                400 => "Bad Request",
                429 => "Too Many Requests",
                500 => "Internal Server Error",
                502 => "Bad Gateway",
                503 => "Service Unavailable",
                _ => "Status",
            };
            let mut resp = format!("HTTP/1.1 {status} {reason}\r\n");
            for (k, v) in headers {
                resp.push_str(&format!("{k}: {v}\r\n"));
            }
            resp.push_str(&format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            ));
            drop(stream.write_all(resp.as_bytes()));
            drop(stream.write_all(body.as_bytes()));
            drop(stream.flush());
        }
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

pub fn test_clock() -> Result<FixedClock, Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(FIXED_UNIX_SECS)?;
    Ok(FixedClock(UtcInstant::from_offset(dt)?))
}

pub fn test_deadline() -> Result<Deadline, Box<dyn std::error::Error>> {
    Deadline::after(Duration::from_secs(5))
        .ok_or_else(|| std::io::Error::other("deadline init failed").into())
}

pub fn test_creds() -> BitgetCredentials {
    BitgetCredentials::new(
        Secret::new(TEST_KEY.to_owned()),
        Secret::new(TEST_SECRET.to_owned()),
        Secret::new(TEST_PASSPHRASE.to_owned()),
    )
}

pub fn test_config(origin: &str) -> BitgetConfig {
    BitgetConfig::new(origin, test_creds())
}

pub fn test_scope(product: Product, mode: Mode) -> Scope {
    Scope {
        venue: Venue::Bitget,
        account_ref: "acct-bg-1".to_owned(),
        market: Market::Crypto,
        product,
        mode,
        request_id: "req-bg-1".to_owned(),
    }
}

pub fn test_intent(symbol: &str, side: OrderSide, leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: "round-bg-1".to_owned(),
        account_id: "acct-bg-1".to_owned(),
        strategy_run_id: "strat-bg-1".to_owned(),
        instrument_id: symbol.to_owned(),
        side,
        leg_seq,
    }
}

pub fn test_policy(
    scope: &Scope,
    max_usdt: &str,
) -> Result<PolicySnapshot, Box<dyn std::error::Error>> {
    let exp_dt = OffsetDateTime::from_unix_timestamp(FIXED_UNIX_SECS + 3600)?;
    Ok(PolicySnapshot {
        account_id: scope.account_ref.clone(),
        venue: scope.venue,
        market: scope.market,
        product: scope.product,
        mode: scope.mode,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        max_notional: Money::parse(max_usdt, Currency::new("USDT")?)?,
        generation: 1,
        expires_at: UtcInstant::from_offset(exp_dt)?,
    })
}

pub fn test_approval(
    intent_key: &IntentKey,
    fingerprint: PayloadFingerprint,
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(FIXED_UNIX_SECS)?;
    Ok(ApprovalRecord {
        intent_key: intent_key.clone(),
        fingerprint,
        generation: 1,
        approval_ref: "appr-bg-1".to_owned(),
        approved_at: UtcInstant::from_offset(dt)?,
    })
}

pub fn run_async<F: std::future::Future<Output = TestResult>>(fut: F) -> TestResult {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(fut)
}
