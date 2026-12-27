use std::{
    collections::{BTreeSet, VecDeque},
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::Duration,
};

use serde_json::{json, Value};

pub use crate::test_ledger::HlTestLedger;

#[derive(Debug, Clone)]
pub struct CapturedHlRequest {
    pub path: String,
    pub body: Value,
}

#[derive(Clone)]
pub struct MockHlReply {
    pub status: u16,
    pub body: String,
}

impl MockHlReply {
    pub fn ok(body: Value) -> Self {
        Self {
            status: 200,
            body: body.to_string(),
        }
    }

    pub fn raw_ok(body: impl Into<String>) -> Self {
        Self {
            status: 200,
            body: body.into(),
        }
    }

    pub fn status(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            body: body.into(),
        }
    }
}

pub struct MockHlServer {
    pub origin: String,
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<CapturedHlRequest>>>,
    handle: thread::JoinHandle<Result<(), std::io::Error>>,
}

impl MockHlServer {
    /// Starts a loopback-only mock `/info` + `/exchange` server replaying `replies` in order.
    pub fn start(replies: Vec<MockHlReply>) -> Result<Self, Box<dyn std::error::Error>> {
        Self::start_inner(replies, false)
    }

    pub fn start_rejecting_duplicate_nonces(
        replies: Vec<MockHlReply>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        Self::start_inner(replies, true)
    }

    fn start_inner(
        replies: Vec<MockHlReply>,
        reject_dup_nonces: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let origin = qb_http_client::loopback_origin(addr)
            .map_err(|_| std::io::Error::other("loopback_origin_failed"))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_ref = Arc::clone(&seen);
        let mut queue = VecDeque::from(replies);
        let mut seen_nonces: BTreeSet<u64> = BTreeSet::new();

        let handle = thread::spawn(move || -> Result<(), std::io::Error> {
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                        let req = read_http_request(&mut stream)?;
                        let dup = reject_dup_nonces
                            && req.path == "/exchange"
                            && req
                                .body
                                .get("nonce")
                                .and_then(Value::as_u64)
                                .is_some_and(|n| !seen_nonces.insert(n));
                        {
                            let mut guard = seen_ref
                                .lock()
                                .map_err(|_| std::io::Error::other("seen lock poisoned"))?;
                            guard.push(req);
                        }
                        if dup {
                            let err = MockHlReply::ok(json!({
                                "status": "err",
                                "response": "Duplicate nonce"
                            }));
                            write_reply(&mut stream, &err);
                        } else if let Some(reply) = queue.pop_front() {
                            write_reply(&mut stream, &reply);
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        pause(Duration::from_millis(5));
                    }
                    Err(err) => return Err(err),
                }
            }
            Ok(())
        });
        Ok(Self {
            origin,
            stop,
            seen,
            handle,
        })
    }

    pub fn finish(self) -> Result<Vec<CapturedHlRequest>, Box<dyn std::error::Error>> {
        self.stop.store(true, Ordering::Release);
        self.handle.join().map_err(|_| "mock server panicked")??;
        let guard = self.seen.lock().map_err(|_| "seen lock poisoned")?;
        Ok(guard.clone())
    }
}

fn write_reply(stream: &mut TcpStream, reply: &MockHlReply) {
    let raw = format!(
        "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        reply.status,
        reply.body.len(),
        reply.body
    );
    drop(stream.write_all(raw.as_bytes()));
    drop(stream.flush());
}

fn pause(duration: Duration) {
    let (_tx, rx) = mpsc::channel::<()>();
    let _ = rx.recv_timeout(duration);
}

fn read_http_request(stream: &mut TcpStream) -> Result<CapturedHlRequest, std::io::Error> {
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(std::io::Error::other("unexpected EOF before headers"));
        }
        if let Some(slice) = chunk.get(..n) {
            buf.extend_from_slice(slice);
        }
        if let Some(pos) = find_header_end(&buf) {
            break pos;
        }
    };
    let head_bytes = buf
        .get(..header_end)
        .ok_or_else(|| std::io::Error::other("header slice"))?;
    let head = String::from_utf8_lossy(head_bytes).into_owned();
    let path = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("")
        .to_owned();
    let content_len = head
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.eq_ignore_ascii_case("content-length") {
                v.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    let body_start = header_end + 4;
    while buf.len() < body_start + content_len {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        if let Some(slice) = chunk.get(..n) {
            buf.extend_from_slice(slice);
        }
    }
    let body_bytes = buf.get(body_start..body_start + content_len).unwrap_or(&[]);
    let body = serde_json::from_slice(body_bytes).unwrap_or(Value::Null);
    Ok(CapturedHlRequest { path, body })
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}
