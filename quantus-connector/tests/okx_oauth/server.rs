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

use serde_json::Value;

#[derive(Debug, Clone)]
pub struct CapturedOAuthCall {
    pub path: String,
    pub body: Value,
}

#[derive(Clone)]
pub enum OAuthServerReply {
    Json {
        status: u16,
        body: String,
        delay_ms: u64,
    },
    DropTcp,
}

pub struct MockOAuthServer {
    pub origin: String,
    stop: Arc<AtomicBool>,
    calls: Arc<Mutex<Vec<CapturedOAuthCall>>>,
    handle: thread::JoinHandle<Result<(), std::io::Error>>,
}

impl MockOAuthServer {
    pub fn start(replies: Vec<OAuthServerReply>) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let calls_ref = Arc::clone(&calls);
        let mut queue = VecDeque::from(replies);

        let handle = thread::spawn(move || -> Result<(), std::io::Error> {
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                        let call = read_oauth_post(&mut stream)?;
                        {
                            let mut guard = calls_ref
                                .lock()
                                .map_err(|_| std::io::Error::other("calls lock poisoned"))?;
                            guard.push(call);
                        }
                        if let Some(reply) = queue.pop_front() {
                            match reply {
                                OAuthServerReply::Json {
                                    status,
                                    body,
                                    delay_ms,
                                } => {
                                    if delay_ms > 0 {
                                        pause(Duration::from_millis(delay_ms));
                                    }
                                    let raw = format!(
                                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                        body.len()
                                    );
                                    drop(stream.write_all(raw.as_bytes()));
                                    drop(stream.flush());
                                }
                                OAuthServerReply::DropTcp => {}
                            }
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
            origin: format!("http://{addr}"),
            stop,
            calls,
            handle,
        })
    }

    pub fn finish(self) -> Result<Vec<CapturedOAuthCall>, Box<dyn std::error::Error>> {
        self.stop.store(true, Ordering::Release);
        self.handle
            .join()
            .map_err(|_| "mock oauth server panicked")??;
        let guard = self.calls.lock().map_err(|_| "calls lock poisoned")?;
        Ok(guard.clone())
    }
}

fn pause(duration: Duration) {
    let (_tx, rx) = mpsc::channel::<()>();
    let _ = rx.recv_timeout(duration);
}

fn read_oauth_post(stream: &mut TcpStream) -> Result<CapturedOAuthCall, std::io::Error> {
    let mut header_bytes = Vec::new();
    let mut byte = [0_u8; 1];
    while !header_bytes.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        header_bytes.extend_from_slice(&byte);
    }
    let header_text = String::from_utf8_lossy(&header_bytes).into_owned();
    let mut lines = header_text.split("\r\n");
    let req_line = lines.next().unwrap_or_default();
    let path = req_line
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_owned();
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
    let mut raw = vec![0_u8; content_length];
    if content_length > 0 {
        stream.read_exact(&mut raw)?;
    }
    let body = serde_json::from_slice::<Value>(&raw).unwrap_or(Value::Null);
    Ok(CapturedOAuthCall { path, body })
}
