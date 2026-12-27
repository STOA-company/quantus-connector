//! Offline `127.0.0.1:0` loopback HTTP wire-mock server & JWT/HMAC signature verifiers.
use std::{
    collections::VecDeque,
    io::{Read, Write},
    sync::{
        atomic::{AtomicBool, AtomicI64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Secret,
};
use quantus_connector::{parse_strict_krw_json, KrwCredentials, KrwJson};
use sha2::{Sha256, Sha512};
use time::OffsetDateTime;
use tokio::net::TcpListener;

type HmacSha256 = Hmac<Sha256>;
type HmacSha512 = Hmac<Sha512>;

pub const TEST_KEY: &str = "synth-krw-api-key";
pub const TEST_SECRET: &str = "synth-krw-api-secret";
pub const BASE_UNIX_SECS: i64 = 1_788_064_000;

pub fn test_creds() -> KrwCredentials {
    KrwCredentials::new(
        Secret::new(TEST_KEY.to_owned()),
        Secret::new(TEST_SECRET.to_owned()),
    )
}

pub fn instant_at(unix_secs: i64) -> Result<UtcInstant, Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(unix_secs)?;
    Ok(UtcInstant::from_offset(dt)?)
}

pub fn deadline_5s() -> Result<Deadline, Box<dyn std::error::Error>> {
    Deadline::after(Duration::from_secs(5)).ok_or_else(|| "deadline_overflow".into())
}

/// Deterministic advancing clock for testing Korbit's 60-second TTL cache without sleeping.
pub struct StepClock {
    secs: AtomicI64,
}

impl StepClock {
    pub fn new(initial_secs: i64) -> Self {
        Self {
            secs: AtomicI64::new(initial_secs),
        }
    }

    pub fn set_secs(&self, value: i64) {
        self.secs.store(value, Ordering::SeqCst);
    }

    pub fn advance_secs(&self, delta: i64) {
        self.secs.fetch_add(delta, Ordering::SeqCst);
    }
}

impl Clock for StepClock {
    fn now(&self) -> Result<UtcInstant, time::error::ComponentRange> {
        let dt = OffsetDateTime::from_unix_timestamp(self.secs.load(Ordering::SeqCst))?;
        UtcInstant::from_offset(dt)
    }
}

#[derive(Debug, Clone)]
pub struct CapturedReq {
    pub method: String,
    pub path: String,
    pub raw_query: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl CapturedReq {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Clone)]
pub enum MockReply {
    Json {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
    DropTcp,
}

pub fn json_ok(body: impl Into<String>) -> MockReply {
    json_status(200, body)
}

pub fn json_status(status: u16, body: impl Into<String>) -> MockReply {
    MockReply::Json {
        status,
        headers: Vec::new(),
        body: body.into(),
    }
}

pub fn json_429(body: impl Into<String>, retry_after: &str) -> MockReply {
    MockReply::Json {
        status: 429,
        headers: vec![("Retry-After".to_owned(), retry_after.to_owned())],
        body: body.into(),
    }
}

pub struct MockKrwServer {
    pub origin: String,
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<CapturedReq>>>,
    handle: thread::JoinHandle<Result<(), std::io::Error>>,
}

impl MockKrwServer {
    pub fn start(initial: Vec<MockReply>) -> Result<Self, std::io::Error> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let queue = Arc::new(Mutex::new(VecDeque::from(initial)));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_ref = Arc::clone(&seen);
        let (addr_tx, addr_rx) = std::sync::mpsc::channel::<Result<String, String>>();
        let handle = thread::spawn(move || run_loop(stop_flag, queue, seen_ref, addr_tx));
        let origin = addr_rx
            .recv()
            .map_err(|_| std::io::Error::other("mock server startup channel closed"))?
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
    queue: Arc<Mutex<VecDeque<MockReply>>>,
    seen: Arc<Mutex<Vec<CapturedReq>>>,
    addr_tx: std::sync::mpsc::Sender<Result<String, String>>,
) -> Result<(), std::io::Error> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async move {
        let listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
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
                handle_conn(stream, &queue, &seen)?;
            }
        }
        Ok(())
    })
}

fn handle_conn(
    stream: tokio::net::TcpStream,
    queue: &Arc<Mutex<VecDeque<MockReply>>>,
    seen: &Arc<Mutex<Vec<CapturedReq>>>,
) -> Result<(), std::io::Error> {
    let mut std_stream = stream.into_std()?;
    std_stream.set_nonblocking(false)?;
    std_stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let req = read_request(&mut std_stream)?;
    {
        let mut g = seen
            .lock()
            .map_err(|_| std::io::Error::other("seen lock poisoned"))?;
        g.push(req);
    }
    let next = {
        let mut q = queue
            .lock()
            .map_err(|_| std::io::Error::other("queue lock poisoned"))?;
        q.pop_front()
    };
    if let Some(MockReply::Json {
        status,
        headers,
        body,
    }) = next
    {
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
    Ok(())
}

fn read_request(stream: &mut std::net::TcpStream) -> Result<CapturedReq, std::io::Error> {
    let mut header_bytes = Vec::new();
    let mut byte = [0u8; 1];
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
    let mut content_length = 0usize;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let trimmed = value.trim().to_owned();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = trimmed.parse::<usize>().unwrap_or(0);
            }
            headers.push((name.trim().to_owned(), trimmed));
        }
    }
    let mut body_bytes = vec![0u8; content_length];
    if content_length > 0 {
        stream.read_exact(&mut body_bytes)?;
    }
    let body = String::from_utf8_lossy(&body_bytes).into_owned();
    Ok(CapturedReq {
        method,
        path,
        raw_query,
        headers,
        body,
    })
}

/// Decodes and cryptographically verifies a `Bearer <jwt>` header (HS256 or HS512).
pub fn verify_bearer_jwt(
    req: &CapturedReq,
    secret: &str,
    expected_alg: &str,
) -> Result<KrwJson, Box<dyn std::error::Error>> {
    let auth = req
        .header("authorization")
        .ok_or("missing authorization header")?;
    let token = auth
        .strip_prefix("Bearer ")
        .ok_or("authorization missing Bearer prefix")?;
    let mut segs = token.split('.');
    let h_b64 = segs.next().ok_or("missing jwt header")?;
    let p_b64 = segs.next().ok_or("missing jwt payload")?;
    let s_b64 = segs.next().ok_or("missing jwt sig")?;
    if segs.next().is_some() {
        return Err("jwt has more than 3 segments".into());
    }
    let header_json = parse_strict_krw_json(&URL_SAFE_NO_PAD.decode(h_b64)?)?;
    assert_eq!(
        header_json.get("alg").and_then(KrwJson::as_str),
        Some(expected_alg)
    );
    assert_eq!(
        header_json.get("typ").and_then(KrwJson::as_str),
        Some("JWT")
    );
    let signing_input = format!("{h_b64}.{p_b64}");
    let expected_sig = match expected_alg {
        "HS256" => {
            let mut mac = HmacSha256::new_from_slice(secret.as_bytes())?;
            mac.update(signing_input.as_bytes());
            URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
        }
        "HS512" => {
            let mut mac = HmacSha512::new_from_slice(secret.as_bytes())?;
            mac.update(signing_input.as_bytes());
            URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
        }
        other => return Err(format!("unexpected alg {other}").into()),
    };
    assert_eq!(s_b64, expected_sig);
    Ok(parse_strict_krw_json(&URL_SAFE_NO_PAD.decode(p_b64)?)?)
}

/// Verifies Korbit's `&signature=<hmac_sha256_hex>` suffix over the exact preceding wire string.
pub fn verify_korbit_wire_sig(wire: &str, secret: &str) -> Result<(), Box<dyn std::error::Error>> {
    let (message, sig) = wire
        .rsplit_once("&signature=")
        .ok_or("missing &signature= suffix")?;
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())?;
    mac.update(message.as_bytes());
    let expected = hex::encode(mac.finalize().into_bytes());
    assert_eq!(sig, expected);
    Ok(())
}

pub fn run_async<F>(fut: F) -> Result<(), Box<dyn std::error::Error>>
where
    F: std::future::Future<Output = Result<(), Box<dyn std::error::Error>>>,
{
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(fut)
}
