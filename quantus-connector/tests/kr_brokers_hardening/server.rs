//! Minimal loopback HTTP server: serves queued replies in order and records every request.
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

use serde_json::Value;

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, Clone)]
pub struct Captured {
    pub method: String,
    pub body: String,
}

#[derive(Debug, Clone)]
pub struct Reply {
    status: u16,
    headers: String,
    body: String,
}

impl Reply {
    pub fn raw(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            headers: String::new(),
            body: body.into(),
        }
    }

    pub fn json(body: &Value) -> Self {
        Self::raw(200, body.to_string())
    }

    /// Adds response header lines, each ending in `\r\n`.
    pub fn with_headers(mut self, headers: &str) -> Self {
        headers.clone_into(&mut self.headers);
        self
    }
}

pub struct Loopback {
    pub origin: String,
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<Captured>>>,
    handle: thread::JoinHandle<()>,
}

impl Loopback {
    /// Serves `replies` in order, then closes later connections without a reply.
    pub fn start(replies: Vec<Reply>) -> TestResult<Self> {
        Self::run(replies, None)
    }

    /// Serves the same reply to every request.
    pub fn always(reply: Reply) -> TestResult<Self> {
        Self::run(Vec::new(), Some(reply))
    }

    fn run(replies: Vec<Reply>, fallback: Option<Reply>) -> TestResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let origin = format!("http://{}", listener.local_addr()?);
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (stop_ref, seen_ref) = (Arc::clone(&stop), Arc::clone(&seen));
        let mut queue = VecDeque::from(replies);
        let handle = thread::spawn(move || {
            while !stop_ref.load(Ordering::Acquire) {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let Ok(request) = read_request(&mut stream) else {
                    continue;
                };
                if let Ok(mut guard) = seen_ref.lock() {
                    guard.push(request);
                }
                if let Some(reply) = queue.pop_front().or_else(|| fallback.clone()) {
                    drop(write_reply(&mut stream, &reply));
                }
            }
        });
        Ok(Self {
            origin,
            stop,
            seen,
            handle,
        })
    }

    /// Stops the server and returns every captured request.
    pub fn finish(self) -> TestResult<Vec<Captured>> {
        self.stop.store(true, Ordering::Release);
        // Wakes the blocking accept so the thread sees the stop flag. A refused connection means the
        // thread already saw it and closed the listener, so the result is ignored.
        let address = self.origin.trim_start_matches("http://");
        drop(TcpStream::connect(address));
        self.handle.join().map_err(|_| "loopback thread failed")?;
        let guard = self.seen.lock().map_err(|_| "seen lock poisoned")?;
        Ok(guard.clone())
    }
}

fn write_reply(stream: &mut TcpStream, reply: &Reply) -> std::io::Result<()> {
    let head = format!(
        "HTTP/1.1 {} X\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n",
        reply.status,
        reply.headers,
        reply.body.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(reply.body.as_bytes())?;
    stream.flush()
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<Captured> {
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        head.extend_from_slice(&byte);
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let mut lines = text.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split_whitespace();
    let method = first.next().unwrap_or_default().to_owned();
    let length = lines
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0_u8; length];
    stream.read_exact(&mut body)?;
    Ok(Captured {
        method,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}
