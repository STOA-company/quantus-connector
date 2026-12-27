use std::{
    collections::{BTreeSet, VecDeque},
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

use quantus_connector::{OrderWireRequest, OrderWireResponse};

use crate::ledger::pause;

type HeaderPairs = Vec<(String, String)>;
type ParsedPost = (HeaderPairs, Vec<u8>);

#[derive(Clone)]
pub enum BrokerAction {
    Accept,
    DropTcpAfterAccept,
    Reject { status: u16, reason: String },
}

#[derive(Debug, Clone)]
pub struct AcceptedBrokerOrder {
    pub vendor_id: String,
    pub client_order_id: String,
    pub accepted_qty: String,
    pub open_remaining: String,
}

#[derive(Debug, Default)]
pub struct BrokerStats {
    pub received_writes: usize,
    pub duplicate_writes: usize,
    pub captured_requests: Vec<OrderWireRequest>,
    pub captured_headers: Vec<HeaderPairs>,
    pub accepted_orders: Vec<AcceptedBrokerOrder>,
    seen_client_ids: BTreeSet<String>,
}

pub struct MockOrderBroker {
    pub origin: String,
    stop: Arc<AtomicBool>,
    stats: Arc<Mutex<BrokerStats>>,
    handle: thread::JoinHandle<Result<(), std::io::Error>>,
}

impl MockOrderBroker {
    pub fn start(actions: Vec<BrokerAction>) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let stats = Arc::new(Mutex::new(BrokerStats::default()));
        let stats_ref = Arc::clone(&stats);
        let mut queue = VecDeque::from(actions);

        let handle = thread::spawn(move || -> Result<(), std::io::Error> {
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                        let action = queue.pop_front().unwrap_or(BrokerAction::Accept);
                        handle_order_connection(&mut stream, action, &stats_ref)?;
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
            handle,
        })
    }

    pub fn finish(self) -> Result<BrokerStats, Box<dyn std::error::Error>> {
        self.stop.store(true, Ordering::Release);
        self.handle.join().map_err(|_| "mock broker panicked")??;
        let guard = self.stats.lock().map_err(|_| "stats lock poisoned")?;
        Ok(BrokerStats {
            received_writes: guard.received_writes,
            duplicate_writes: guard.duplicate_writes,
            captured_requests: guard.captured_requests.clone(),
            captured_headers: guard.captured_headers.clone(),
            accepted_orders: guard.accepted_orders.clone(),
            seen_client_ids: guard.seen_client_ids.clone(),
        })
    }
}

fn handle_order_connection(
    stream: &mut TcpStream,
    action: BrokerAction,
    stats: &Arc<Mutex<BrokerStats>>,
) -> Result<(), std::io::Error> {
    let (headers, body) = read_http_post(stream)?;
    let wire_req: OrderWireRequest = serde_json::from_slice(&body)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

    let vendor_id = {
        let mut guard = stats
            .lock()
            .map_err(|_| std::io::Error::other("stats lock poisoned"))?;
        guard.received_writes += 1;
        if !guard
            .seen_client_ids
            .insert(wire_req.client_order_id.clone())
        {
            guard.duplicate_writes += 1;
        }
        guard.captured_requests.push(wire_req.clone());
        guard.captured_headers.push(headers);
        let id = format!("VND-{:06}", guard.received_writes);
        if matches!(
            action,
            BrokerAction::Accept | BrokerAction::DropTcpAfterAccept
        ) {
            guard.accepted_orders.push(AcceptedBrokerOrder {
                vendor_id: id.clone(),
                client_order_id: wire_req.client_order_id.clone(),
                accepted_qty: wire_req.quantity.clone(),
                open_remaining: wire_req.quantity.clone(),
            });
        }
        id
    };

    match action {
        BrokerAction::DropTcpAfterAccept => Ok(()),
        BrokerAction::Accept => {
            let reply = OrderWireResponse {
                status: "ACCEPTED".to_owned(),
                vendor_id: Some(vendor_id),
                client_order_id: Some(wire_req.client_order_id),
                accepted_qty: Some(wire_req.quantity),
                reason: None,
            };
            write_json_reply(stream, 200, "OK", &reply)
        }
        BrokerAction::Reject { status, reason } => {
            let reply = OrderWireResponse {
                status: "REJECTED".to_owned(),
                vendor_id: None,
                client_order_id: Some(wire_req.client_order_id),
                accepted_qty: None,
                reason: Some(reason),
            };
            write_json_reply(stream, status, "Unprocessable Entity", &reply)
        }
    }
}

fn read_http_post(stream: &mut TcpStream) -> Result<ParsedPost, std::io::Error> {
    let mut header_bytes = Vec::new();
    let mut byte = [0_u8; 1];
    while !header_bytes.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        header_bytes.extend_from_slice(&byte);
    }
    let header_text = String::from_utf8_lossy(&header_bytes).into_owned();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    for line in header_text.split("\r\n").skip(1) {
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
    let mut body = vec![0_u8; content_length];
    if content_length > 0 {
        stream.read_exact(&mut body)?;
    }
    Ok((headers, body))
}

fn write_json_reply(
    stream: &mut TcpStream,
    code: u16,
    phrase: &str,
    payload: &OrderWireResponse,
) -> Result<(), std::io::Error> {
    let json = serde_json::to_string(payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let raw = format!(
        "HTTP/1.1 {code} {phrase}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json}",
        json.len()
    );
    drop(stream.write_all(raw.as_bytes()));
    drop(stream.flush());
    Ok(())
}
