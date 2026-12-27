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

pub const SYNTH_COOKIE: &str = "synth-ord-cookie-secret-99";
pub const SYNTH_ACCOUNT_HEADER: &str = "0x3333333333333333333333333333333333333333";

#[derive(Debug, Clone)]
pub struct CapturedHttp {
    pub path: String,
    pub raw_body: Vec<u8>,
}

impl CapturedHttp {
    pub fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.raw_body).into_owned()
    }
}

#[derive(Clone)]
pub enum ServerReply {
    Json {
        status: u16,
        headers: Vec<(String, String)>,
        body: String,
    },
    DropTcp,
}

impl ServerReply {
    pub fn json(status: u16, body: impl Into<String>) -> Self {
        Self::Json {
            status,
            headers: Vec::new(),
            body: body.into(),
        }
    }

    pub fn json_with_retry_after(status: u16, retry_after: &str, body: impl Into<String>) -> Self {
        Self::Json {
            status,
            headers: vec![("Retry-After".to_owned(), retry_after.to_owned())],
            body: body.into(),
        }
    }

    pub fn login_ok() -> Self {
        Self::Json {
            status: 200,
            headers: vec![
                (
                    "Set-Cookie".to_owned(),
                    format!("gravity={SYNTH_COOKIE}; Path=/; HttpOnly"),
                ),
                (
                    "X-Grvt-Account-Id".to_owned(),
                    SYNTH_ACCOUNT_HEADER.to_owned(),
                ),
            ],
            body: "{\"status\":\"ok\"}".to_owned(),
        }
    }
}

pub struct MockGrvtOrderServer {
    pub origin: String,
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<CapturedHttp>>>,
    handle: thread::JoinHandle<Result<(), std::io::Error>>,
}

impl MockGrvtOrderServer {
    pub fn start(replies: Vec<ServerReply>) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_ref = Arc::clone(&seen);
        let mut queue = VecDeque::from(replies);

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
                        if let Some(reply) = queue.pop_front() {
                            write_reply(&mut stream, reply);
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
            seen,
            handle,
        })
    }

    pub fn finish(self) -> Result<Vec<CapturedHttp>, Box<dyn std::error::Error>> {
        self.stop.store(true, Ordering::Release);
        self.handle.join().map_err(|_| "mock server panicked")??;
        let guard = self.seen.lock().map_err(|_| "seen lock poisoned")?;
        Ok(guard.clone())
    }
}

fn write_reply(stream: &mut TcpStream, reply: ServerReply) {
    match reply {
        ServerReply::Json {
            status,
            headers,
            body,
        } => {
            let mut extra = String::new();
            for (k, v) in headers {
                extra.push_str(&format!("{k}: {v}\r\n"));
            }
            let raw = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            drop(stream.write_all(raw.as_bytes()));
            drop(stream.flush());
        }
        ServerReply::DropTcp => {}
    }
}

fn pause(duration: Duration) {
    let (_tx, rx) = mpsc::channel::<()>();
    let _ = rx.recv_timeout(duration);
}

fn read_http_request(stream: &mut TcpStream) -> Result<CapturedHttp, std::io::Error> {
    let mut header_bytes = Vec::new();
    let mut byte = [0_u8; 1];
    while !header_bytes.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        header_bytes.extend_from_slice(&byte);
    }
    let header_text = String::from_utf8_lossy(&header_bytes).into_owned();
    let mut lines = header_text.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let path = first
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
    let mut raw_body = vec![0_u8; content_length];
    if content_length > 0 {
        stream.read_exact(&mut raw_body)?;
    }
    Ok(CapturedHttp { path, raw_body })
}
