use std::{
    collections::VecDeque,
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

pub const TEST_KEY: &str = "synth-okx-rec-key";
pub const TEST_SECRET: &str = "synth-okx-rec-secret";
pub const TEST_PASS: &str = "synth-okx-rec-pass";
pub const TEST_BROKER_CODE: &str = "RECONBRK1";
pub const TEST_OAUTH_TOKEN: &str = "synth-okx-rec-oauth-token";
pub const FIXED_UNIX_SECS: i64 = 1_763_769_600;
pub const EXPECTED_ISO_TS: &str = "2025-11-22T00:00:00.000Z";

#[derive(Debug, Clone)]
pub struct CapturedReq {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub raw_body: Vec<u8>,
    pub api_sig_valid: bool,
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
    Json { status: u16, body: String },
    DropTcp,
}

pub struct MockOkxReconcileServer {
    pub origin: String,
    stop: Arc<AtomicBool>,
    queue: Arc<Mutex<VecDeque<MockReply>>>,
    seen: Arc<Mutex<Vec<CapturedReq>>>,
    handle: thread::JoinHandle<Result<(), std::io::Error>>,
}

impl MockOkxReconcileServer {
    pub fn start(initial: Vec<MockReply>) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let queue = Arc::new(Mutex::new(VecDeque::from(initial)));
        let queue_ref = Arc::clone(&queue);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_ref = Arc::clone(&seen);

        let handle = thread::spawn(move || -> Result<(), std::io::Error> {
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                        let req = read_http_request(&mut stream)?;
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
                            drop(stream.write_all(raw.as_bytes()));
                            drop(stream.flush());
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        let (_tx, rx) = mpsc::channel::<()>();
                        let _ = rx.recv_timeout(Duration::from_millis(5));
                    }
                    Err(err) => return Err(err),
                }
            }
            Ok(())
        });

        Ok(Self {
            origin: format!("http://{addr}"),
            stop,
            queue,
            seen,
            handle,
        })
    }

    pub fn enqueue(&self, replies: Vec<MockReply>) -> Result<(), Box<dyn std::error::Error>> {
        let mut guard = self.queue.lock().map_err(|_| "queue lock poisoned")?;
        guard.extend(replies);
        Ok(())
    }

    pub fn finish(self) -> Result<Vec<CapturedReq>, Box<dyn std::error::Error>> {
        self.stop.store(true, Ordering::Release);
        self.handle.join().map_err(|_| "mock server panicked")??;
        let guard = self.seen.lock().map_err(|_| "seen lock poisoned")?;
        Ok(guard.clone())
    }
}

pub fn json_ok(body: impl Into<String>) -> MockReply {
    MockReply::Json {
        status: 200,
        body: body.into(),
    }
}

fn read_http_request(stream: &mut TcpStream) -> Result<CapturedReq, std::io::Error> {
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
            headers.push((name.trim().to_ascii_lowercase(), trimmed));
        }
    }
    let mut raw_body = vec![0_u8; content_length];
    if content_length > 0 {
        stream.read_exact(&mut raw_body)?;
    }
    let api_sig_valid = verify_api_sig(&method, &target, &headers, &raw_body);
    Ok(CapturedReq {
        method,
        target,
        headers,
        raw_body,
        api_sig_valid,
    })
}

fn verify_api_sig(method: &str, target: &str, headers: &[(String, String)], body: &[u8]) -> bool {
    let find = |k: &str| {
        headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(k))
            .map(|(_, val)| val.as_str())
    };
    let (Some(ts), Some(sig), Some(key), Some(pass)) = (
        find("ok-access-timestamp"),
        find("ok-access-sign"),
        find("ok-access-key"),
        find("ok-access-passphrase"),
    ) else {
        return false;
    };
    if key != TEST_KEY || pass != TEST_PASS || ts != EXPECTED_ISO_TS {
        return false;
    }
    let body_str = String::from_utf8_lossy(body);
    let prehash = format!("{ts}{method}{target}{body_str}");
    let Ok(mut mac) = HmacSha256::new_from_slice(TEST_SECRET.as_bytes()) else {
        return false;
    };
    mac.update(prehash.as_bytes());
    let expected = BASE64_STANDARD.encode(mac.finalize().into_bytes());
    sig == expected
}
