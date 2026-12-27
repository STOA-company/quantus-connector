//! `127.0.0.1` mock server that captures raw request bytes; it answers every request alike.
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

use crate::support::TestError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawRequest {
    pub head: String,
    pub body: String,
}

impl RawRequest {
    pub fn target(&self) -> Option<&str> {
        self.head.split_whitespace().nth(1)
    }

    pub fn query(&self, key: &str) -> Option<&str> {
        let (_, query) = self.target()?.split_once('?')?;
        query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.head
            .split("\r\n")
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim())
    }

    /// The request with every line for the `names` headers removed.
    pub fn without_headers(&self, names: &[&str]) -> Self {
        let kept: Vec<&str> = self
            .head
            .split("\r\n")
            .filter(|line| {
                line.split_once(':')
                    .is_none_or(|(k, _)| !names.iter().any(|name| k.eq_ignore_ascii_case(name)))
            })
            .collect();
        Self {
            head: kept.join("\r\n"),
            body: self.body.clone(),
        }
    }
}

pub struct MockServer {
    pub origin: String,
    stop: Arc<AtomicBool>,
    handle: thread::JoinHandle<Result<Vec<RawRequest>, std::io::Error>>,
}

impl MockServer {
    pub fn start(reply: &'static str) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let origin = format!("http://{}", listener.local_addr()?);
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let mut seen = Vec::new();
            loop {
                let (stream, _) = listener.accept()?;
                if stopping.load(Ordering::Acquire) {
                    return Ok(seen);
                }
                seen.push(serve(stream, reply)?);
            }
        });
        Ok(Self {
            origin,
            stop,
            handle,
        })
    }

    pub fn finish(self) -> Result<Vec<RawRequest>, TestError> {
        self.stop.store(true, Ordering::Release);
        let addr = self.origin.trim_start_matches("http://");
        // A refused connection means the thread already saw the stop flag and closed the listener.
        drop(TcpStream::connect(addr));
        Ok(self.handle.join().map_err(|_| "mock server panicked")??)
    }
}

fn serve(mut stream: TcpStream, reply: &str) -> Result<RawRequest, std::io::Error> {
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let mut head = Vec::new();
    let mut byte = [0_u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        head.extend_from_slice(&byte);
    }
    let mut request = RawRequest {
        head: String::from_utf8_lossy(&head).into_owned(),
        body: String::new(),
    };
    let length = request
        .header("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0_u8; length];
    stream.read_exact(&mut body)?;
    request.body = String::from_utf8_lossy(&body).into_owned();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    )?;
    Ok(request)
}
