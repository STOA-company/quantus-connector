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

use tokio::net::TcpListener;

pub const TEST_TOKEN: &str = "synth-toss-read-token-01";
pub const TEST_ACCOUNT_SEQ: u64 = 7;
pub const FIXED_UNIX_SECS: i64 = 1_760_623_200; // 2025-10-16 14:00:00 UTC (10:00 EDT Thu)

#[derive(Debug, Clone)]
pub struct CapturedReq {
    pub method: String,
    pub path: String,
    pub raw_query: String,
    pub headers: Vec<(String, String)>,
}

impl CapturedReq {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn has_valid_toss_headers(&self) -> bool {
        self.header("authorization") == Some(&format!("Bearer {TEST_TOKEN}"))
            && self.header("x-tossinvest-account") == Some(&TEST_ACCOUNT_SEQ.to_string())
            && self.header("content-type") == Some("application/json")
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

pub struct MockTossServer {
    pub origin: String,
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<CapturedReq>>>,
    handle: thread::JoinHandle<Result<(), std::io::Error>>,
}

impl MockTossServer {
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
    Ok(CapturedReq {
        method,
        path,
        raw_query,
        headers,
    })
}
