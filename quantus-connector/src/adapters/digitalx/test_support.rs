//! Shared loopback HTTP/1.1 mock server for offline global adapter contract tests.
#[cfg(test)]
pub(crate) mod inner {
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

    use qb_types::time::{Deadline, FixedClock, UtcInstant};
    use time::OffsetDateTime;

    pub(crate) use crate::adapters::digitalx::test_ledger::inner::MemLedger;

    pub(crate) type TestResult = Result<(), Box<dyn std::error::Error>>;

    pub(crate) fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
    }

    pub(crate) fn clock_at(unix_secs: i64) -> Result<FixedClock, Box<dyn std::error::Error>> {
        let dt = OffsetDateTime::from_unix_timestamp(unix_secs)?;
        Ok(FixedClock(UtcInstant::from_offset(dt)?))
    }

    pub(crate) fn deadline_5s() -> Result<Deadline, Box<dyn std::error::Error>> {
        Deadline::after(Duration::from_secs(5))
            .ok_or_else(|| std::io::Error::other("deadline overflow").into())
    }

    #[derive(Debug, Clone)]
    pub(crate) struct RecordedRequest {
        pub(crate) method: String,
        pub(crate) target: String,
        pub(crate) headers: Vec<(String, String)>,
        pub(crate) body: String,
    }

    impl RecordedRequest {
        pub(crate) fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.as_str())
        }

        pub(crate) fn path(&self) -> &str {
            self.target
                .split_once('?')
                .map_or(self.target.as_str(), |(p, _)| p)
        }

        pub(crate) fn query(&self) -> &str {
            self.target.split_once('?').map_or("", |(_, q)| q)
        }
    }

    #[derive(Clone)]
    pub(crate) enum MockResponse {
        Raw {
            status: u16,
            headers: Vec<(String, String)>,
            body: Vec<u8>,
        },
        DropTcp,
    }

    impl MockResponse {
        pub(crate) fn json(status: u16, body: impl Into<String>) -> Self {
            Self::Raw {
                status,
                headers: vec![("Content-Type".to_owned(), "application/json".to_owned())],
                body: body.into().into_bytes(),
            }
        }

        pub(crate) fn json_with_header(
            status: u16,
            name: &str,
            value: &str,
            body: impl Into<String>,
        ) -> Self {
            Self::Raw {
                status,
                headers: vec![
                    ("Content-Type".to_owned(), "application/json".to_owned()),
                    (name.to_owned(), value.to_owned()),
                ],
                body: body.into().into_bytes(),
            }
        }

        pub(crate) fn text(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
            Self::Raw {
                status,
                headers: vec![("Content-Type".to_owned(), content_type.to_owned())],
                body: body.into(),
            }
        }
    }

    pub(crate) struct LoopbackServer {
        pub(crate) origin: String,
        addr: String,
        stop: Arc<AtomicBool>,
        seen: Arc<Mutex<Vec<RecordedRequest>>>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl LoopbackServer {
        pub(crate) fn start(responses: Vec<MockResponse>) -> Result<Self, std::io::Error> {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let addr = listener.local_addr()?.to_string();
            let origin = format!("http://{addr}");
            let stop = Arc::new(AtomicBool::new(false));
            let stop_c = Arc::clone(&stop);
            let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let seen_c = Arc::clone(&seen);
            let handle = thread::spawn(move || {
                for incoming in listener.incoming() {
                    if stop_c.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(mut stream) = incoming else { break };
                    if stop_c.load(Ordering::SeqCst) {
                        break;
                    }
                    drop(stream.set_read_timeout(Some(Duration::from_secs(2))));
                    if let Some(req) = read_http_request(&mut stream) {
                        if let Ok(mut guard) = seen_c.lock() {
                            guard.push(req);
                        }
                        match queue.lock().ok().and_then(|mut q| q.pop_front()) {
                            Some(MockResponse::Raw {
                                status,
                                headers,
                                body,
                            }) => write_http_response(&mut stream, status, &headers, &body),
                            Some(MockResponse::DropTcp) => drop(stream),
                            None => write_http_response(&mut stream, 500, &[], b"no mock reply"),
                        }
                    }
                }
            });
            Ok(Self {
                origin,
                addr,
                stop,
                seen,
                handle: Some(handle),
            })
        }

        pub(crate) fn requests(&self) -> Vec<RecordedRequest> {
            self.seen.lock().map(|g| g.clone()).unwrap_or_default()
        }
    }

    impl Drop for LoopbackServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            drop(TcpStream::connect(&self.addr));
            if let Some(handle) = self.handle.take() {
                drop(handle.join());
            }
        }
    }

    fn read_http_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                return None;
            }
            if let Some(slice) = chunk.get(..n) {
                buf.extend_from_slice(slice);
            }
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos;
            }
            if buf.len() > 262_144 {
                return None;
            }
        };
        let head_str = std::str::from_utf8(buf.get(..header_end)?).ok()?;
        let mut lines = head_str.split("\r\n");
        let mut parts = lines.next()?.split_whitespace();
        let method = parts.next()?.to_owned();
        let target = parts.next()?.to_owned();
        let mut headers = Vec::new();
        let mut content_len = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim().to_owned();
                let val = v.trim().to_owned();
                if key.eq_ignore_ascii_case("content-length") {
                    content_len = val.parse::<usize>().unwrap_or(0);
                }
                headers.push((key, val));
            }
        }
        let body_start = header_end.checked_add(4)?;
        let needed = body_start.checked_add(content_len)?;
        while buf.len() < needed {
            let n = stream.read(&mut chunk).ok()?;
            if n == 0 {
                break;
            }
            if let Some(slice) = chunk.get(..n) {
                buf.extend_from_slice(slice);
            }
        }
        let body =
            String::from_utf8_lossy(buf.get(body_start..buf.len().min(needed)).unwrap_or(&[]))
                .into_owned();
        Some(RecordedRequest {
            method,
            target,
            headers,
            body,
        })
    }

    fn write_http_response(
        stream: &mut TcpStream,
        status: u16,
        headers: &[(String, String)],
        body: &[u8],
    ) {
        let mut resp = format!(
            "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len()
        );
        for (k, v) in headers {
            resp.push_str(k);
            resp.push_str(": ");
            resp.push_str(v);
            resp.push_str("\r\n");
        }
        resp.push_str("\r\n");
        drop(stream.write_all(resp.as_bytes()));
        drop(stream.write_all(body));
        drop(stream.flush());
    }
}
