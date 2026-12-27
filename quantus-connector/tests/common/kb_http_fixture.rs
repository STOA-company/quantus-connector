//! Loopback broker HTTP fixture with request capture and scripted replies.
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

use serde::Serialize;
use serde_json::{json, Value};
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
pub struct CapturedKbReq {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub raw_body: Vec<u8>,
}

impl CapturedKbReq {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn tr(&self) -> Option<&str> {
        self.path.strip_prefix("/api/v1/")
    }

    pub fn json_body(&self) -> Result<Value, serde_json::Error> {
        serde_json::from_slice(&self.raw_body)
    }
}

#[derive(Clone)]
pub enum MockReply {
    Json { status: u16, body: String },
    Redirect { status: u16, location: String },
    DropTcp,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct KbResponse<T> {
    data_header: KbResponseHeader,
    data_body: T,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct KbResponseHeader {
    result_code: &'static str,
    result_message: &'static str,
    process_flag: &'static str,
    process_code: &'static str,
}

pub fn kb_ok(data_body: impl Serialize) -> MockReply {
    MockReply::Json {
        status: 200,
        body: json!(KbResponse {
            data_header: KbResponseHeader {
                result_code: "200",
                result_message: "정상",
                process_flag: "A",
                process_code: "0005",
            },
            data_body,
        })
        .to_string(),
    }
}

pub fn kb_flag_b(process_code: &str, data_body: Value) -> MockReply {
    MockReply::Json {
        status: 200,
        body: json!({
            "dataHeader": {
                "resultCode": "200", "resultMessage": "성공",
                "processFlag": "B", "processCode": process_code
            },
            "dataBody": data_body
        })
        .to_string(),
    }
}

pub fn kb_http(status: u16, body: impl Into<String>) -> MockReply {
    MockReply::Json {
        status,
        body: body.into(),
    }
}

pub struct MockKbOrderServer {
    pub origin: String,
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<CapturedKbReq>>>,
    handle: thread::JoinHandle<Result<(), std::io::Error>>,
}

impl MockKbOrderServer {
    pub fn start(initial: Vec<MockReply>) -> Result<Self, std::io::Error> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let queue = Arc::new(Mutex::new(VecDeque::from(initial)));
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

    pub fn finish(self) -> Result<Vec<CapturedKbReq>, Box<dyn std::error::Error>> {
        self.stop.store(true, Ordering::Release);
        self.handle.join().map_err(|_| "mock server panicked")??;
        let guard = self.seen.lock().map_err(|_| "seen lock poisoned")?;
        Ok(guard.clone())
    }

    pub fn request_count(&self) -> Result<usize, &'static str> {
        self.seen
            .lock()
            .map(|seen| seen.len())
            .map_err(|_| "seen lock poisoned")
    }
}

fn run_server(
    stop: Arc<AtomicBool>,
    queue: Arc<Mutex<VecDeque<MockReply>>>,
    seen: Arc<Mutex<Vec<CapturedKbReq>>>,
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
        while !stop.load(Ordering::Acquire) {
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
    seen: &Arc<Mutex<Vec<CapturedKbReq>>>,
) -> Result<(), std::io::Error> {
    let mut std_stream = stream.into_std()?;
    std_stream.set_nonblocking(false)?;
    std_stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let req = read_http_req(&mut std_stream)?;
    seen.lock()
        .map_err(|_| std::io::Error::other("seen lock poisoned"))?
        .push(req);
    let next = queue
        .lock()
        .map_err(|_| std::io::Error::other("queue lock poisoned"))?
        .pop_front();
    match next {
        Some(MockReply::Json { status, body }) => {
            let raw = format!(
                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            drop(std_stream.write_all(raw.as_bytes()));
            drop(std_stream.flush());
        }
        Some(MockReply::Redirect { status, location }) => {
            let raw = format!(
                "HTTP/1.1 {status} Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            drop(std_stream.write_all(raw.as_bytes()));
            drop(std_stream.flush());
        }
        Some(MockReply::DropTcp) | None => {}
    }
    Ok(())
}

fn read_http_req(stream: &mut std::net::TcpStream) -> Result<CapturedKbReq, std::io::Error> {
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
    let path = parts.next().unwrap_or_default().to_owned();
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
    Ok(CapturedKbReq {
        method,
        path,
        headers,
        raw_body,
    })
}
