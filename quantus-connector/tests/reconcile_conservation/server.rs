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

use quantus_connector::{OrderWireRequest, OrderWireResponse, ReconcileWirePage};

use crate::ledger::pause;

#[derive(Clone)]
pub enum PostReply {
    Accept(String),
    DropTcpAfterAccept,
}

#[derive(Clone)]
pub enum GetReply {
    Page(ReconcileWirePage),
    DropTcpBeforeHeaders,
}

#[derive(Debug, Default, Clone)]
pub struct ServerStats {
    pub post_writes: usize,
    pub get_requests: Vec<String>,
}

pub struct MockBrokerReconcileServer {
    pub origin: String,
    stop: Arc<AtomicBool>,
    stats: Arc<Mutex<ServerStats>>,
    get_queue: Arc<Mutex<VecDeque<GetReply>>>,
    handle: thread::JoinHandle<Result<(), std::io::Error>>,
}

impl MockBrokerReconcileServer {
    pub fn start(post_replies: Vec<PostReply>) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let stats = Arc::new(Mutex::new(ServerStats::default()));
        let stats_ref = Arc::clone(&stats);
        let get_queue = Arc::new(Mutex::new(VecDeque::new()));
        let get_ref = Arc::clone(&get_queue);
        let mut posts = VecDeque::from(post_replies);

        let handle = thread::spawn(move || -> Result<(), std::io::Error> {
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                        serve_connection(&mut stream, &mut posts, &get_ref, &stats_ref)?;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        pause(Duration::from_millis(5));
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(())
        });

        Ok(Self {
            origin: format!("http://{address}"),
            stop,
            stats,
            get_queue,
            handle,
        })
    }

    pub fn enqueue_gets(&self, replies: Vec<GetReply>) -> Result<(), Box<dyn std::error::Error>> {
        let mut guard = self.get_queue.lock().map_err(|_| "get queue poisoned")?;
        guard.extend(replies);
        Ok(())
    }

    pub fn finish(self) -> Result<ServerStats, Box<dyn std::error::Error>> {
        self.stop.store(true, Ordering::Release);
        self.handle.join().map_err(|_| "server panicked")??;
        let guard = self.stats.lock().map_err(|_| "stats lock poisoned")?;
        Ok(guard.clone())
    }
}

fn serve_connection(
    stream: &mut TcpStream,
    posts: &mut VecDeque<PostReply>,
    get_queue: &Arc<Mutex<VecDeque<GetReply>>>,
    stats: &Arc<Mutex<ServerStats>>,
) -> Result<(), std::io::Error> {
    let (method, target, body) = read_http_request(stream)?;
    if method == "POST" {
        let wire_req: OrderWireRequest = serde_json::from_slice(&body)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        {
            let mut guard = stats
                .lock()
                .map_err(|_| std::io::Error::other("stats lock poisoned"))?;
            guard.post_writes += 1;
        }
        match posts.pop_front().unwrap_or(PostReply::DropTcpAfterAccept) {
            PostReply::DropTcpAfterAccept => Ok(()),
            PostReply::Accept(vendor_id) => {
                let response = OrderWireResponse {
                    status: "ACCEPTED".to_owned(),
                    vendor_id: Some(vendor_id),
                    client_order_id: Some(wire_req.client_order_id),
                    accepted_qty: Some(wire_req.quantity),
                    reason: None,
                };
                write_json_ok(stream, &response)
            }
        }
    } else if method == "GET" {
        {
            let mut guard = stats
                .lock()
                .map_err(|_| std::io::Error::other("stats lock poisoned"))?;
            guard.get_requests.push(target);
        }
        let next = get_queue
            .lock()
            .map_err(|_| std::io::Error::other("get queue poisoned"))?
            .pop_front();
        match next {
            Some(GetReply::Page(page)) => write_json_ok(stream, &page),
            Some(GetReply::DropTcpBeforeHeaders) | None => Ok(()),
        }
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("unexpected HTTP method: {method}"),
        ))
    }
}

fn read_http_request(stream: &mut TcpStream) -> Result<(String, String, Vec<u8>), std::io::Error> {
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
    let mut body = vec![0_u8; content_length];
    if content_length > 0 {
        stream.read_exact(&mut body)?;
    }
    Ok((method, target, body))
}

fn write_json_ok<T: serde::Serialize>(
    stream: &mut TcpStream,
    payload: &T,
) -> Result<(), std::io::Error> {
    let json = serde_json::to_string(payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let raw = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
        json.len()
    );
    drop(stream.write_all(raw.as_bytes()));
    drop(stream.flush());
    Ok(())
}
