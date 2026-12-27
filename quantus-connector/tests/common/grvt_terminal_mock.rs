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

pub struct MockReply {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

pub struct LoopbackServer {
    pub origin: String,
    stop: Arc<AtomicBool>,
    seen_paths: Arc<Mutex<Vec<String>>>,
    handle: thread::JoinHandle<Result<(), std::io::Error>>,
}

impl LoopbackServer {
    pub fn start(replies: Vec<MockReply>) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_ref = Arc::clone(&stop);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_ref = Arc::clone(&seen);
        let mut queue = VecDeque::from(replies);
        let handle = thread::spawn(move || -> Result<(), std::io::Error> {
            while !stop_ref.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                        let path = read_req_path(&mut stream)?;
                        seen_ref
                            .lock()
                            .map_err(|_| std::io::Error::other("lock"))?
                            .push(path);
                        if let Some(reply) = queue.pop_front() {
                            write_http_reply(&mut stream, reply);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        let (_tx, rx) = mpsc::channel::<()>();
                        let _ = rx.recv_timeout(Duration::from_millis(5));
                    }
                    Err(e) => return Err(e),
                }
            }
            Ok(())
        });
        Ok(Self {
            origin: format!("http://{addr}"),
            stop,
            seen_paths: seen,
            handle,
        })
    }

    pub fn finish(self) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        self.stop.store(true, Ordering::Release);
        self.handle.join().map_err(|_| "server panicked")??;
        let paths = self.seen_paths.lock().map_err(|_| "lock poisoned")?.clone();
        Ok(paths)
    }
}

fn read_req_path(stream: &mut TcpStream) -> Result<String, std::io::Error> {
    let mut buf = Vec::new();
    let mut byte = [0_u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        buf.extend_from_slice(&byte);
    }
    let head = String::from_utf8_lossy(&buf);
    let mut lines = head.split("\r\n");
    let path = lines
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    let mut cl = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                cl = v.trim().parse::<usize>().unwrap_or(0);
            }
        }
    }
    if cl > 0 {
        let mut body = vec![0_u8; cl];
        stream.read_exact(&mut body)?;
    }
    Ok(path)
}

fn write_http_reply(stream: &mut TcpStream, reply: MockReply) {
    let extra: String = reply
        .headers
        .into_iter()
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect();
    let raw = format!(
        "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        reply.status,
        reply.body.len(),
        reply.body
    );
    drop(stream.write_all(raw.as_bytes()));
    drop(stream.flush());
}
