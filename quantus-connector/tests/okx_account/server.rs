use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

pub const TEST_KEY: &str = "synth-okx-key-001";
pub const TEST_SECRET: &str = "synth-okx-secret-999";
pub const TEST_PASSPHRASE: &str = "synth-okx-pass-777";
pub const TEST_OAUTH_TOKEN: &str = "synth-okx-oauth-bearer-abc123";
pub const FIXED_UNIX_NANOS: i128 = 1_763_769_600_123_000_000;
pub const EXPECTED_ISO_TS: &str = "2025-11-22T00:00:00.123Z";

pub struct CapturedOkxRequest {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub api_key_sig_valid: bool,
}

impl CapturedOkxRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Clone)]
pub enum Reply {
    Raw(Vec<u8>),
    DisconnectBeforeHeaders,
}

pub struct OkxLoopbackServer {
    pub origin: String,
    stop: Arc<AtomicBool>,
    handle: thread::JoinHandle<Result<Vec<CapturedOkxRequest>, std::io::Error>>,
}

impl OkxLoopbackServer {
    pub fn start(replies: Vec<Reply>) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || -> Result<Vec<CapturedOkxRequest>, std::io::Error> {
            let mut captured = Vec::new();
            let mut index = 0usize;
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                        let request = read_okx_request(&mut stream)?;
                        captured.push(request);
                        if let Some(reply) = replies.get(index) {
                            match reply {
                                Reply::Raw(bytes) => {
                                    drop(stream.write_all(bytes));
                                    drop(stream.flush());
                                }
                                Reply::DisconnectBeforeHeaders => {}
                            }
                        }
                        index += 1;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        pause(Duration::from_millis(5));
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(captured)
        });
        Ok(Self {
            origin: format!("http://{address}"),
            stop,
            handle,
        })
    }

    pub fn finish(self) -> Result<Vec<CapturedOkxRequest>, Box<dyn std::error::Error>> {
        self.stop.store(true, Ordering::Release);
        let captured = self.handle.join().map_err(|_| "server thread panicked")??;
        Ok(captured)
    }
}

fn pause(duration: Duration) {
    let (_tx, rx) = mpsc::channel::<()>();
    let _ = rx.recv_timeout(duration);
}

fn read_okx_request(stream: &mut TcpStream) -> Result<CapturedOkxRequest, std::io::Error> {
    let mut header_bytes = Vec::new();
    let mut byte = [0_u8; 1];
    while !header_bytes.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        header_bytes.extend_from_slice(&byte);
    }
    let text = String::from_utf8_lossy(&header_bytes).into_owned();
    let mut lines = text.split("\r\n");
    let req_line = lines.next().unwrap_or_default();
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    let api_key_sig_valid = verify_okx_hmac(&method, &target, &headers);
    Ok(CapturedOkxRequest {
        method,
        target,
        headers,
        api_key_sig_valid,
    })
}

fn verify_okx_hmac(method: &str, target: &str, headers: &[(String, String)]) -> bool {
    let find = |k: &str| {
        headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(k))
            .map(|(_, val)| val.as_str())
    };
    let (Some(ts), Some(sig), Some(key), Some(pass)) = (
        find("ok-access-timestamp"),
        find("ok-access-sign"),
        find("ok-access-key"),
        find("ok-access-passphrase"),
    ) else {
        return false;
    };
    if key != TEST_KEY || pass != TEST_PASSPHRASE || ts != EXPECTED_ISO_TS {
        return false;
    }
    let prehash = format!("{ts}{method}{target}");
    let Ok(mut mac) = HmacSha256::new_from_slice(TEST_SECRET.as_bytes()) else {
        return false;
    };
    mac.update(prehash.as_bytes());
    let expected = BASE64_STANDARD.encode(mac.finalize().into_bytes());
    sig == expected
}

pub fn http_reply(code: u16, reason: &str, body: &str) -> Reply {
    Reply::Raw(
        format!(
            "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes(),
    )
}

pub fn okx_balance_json(details_json: &str) -> String {
    format!(r#"{{"code":"0","msg":"","data":[{{"details":[{details_json}]}}]}}"#)
}

pub fn okx_config_json(level: Option<&str>) -> String {
    match level {
        Some(lv) => format!(
            r#"{{"code":"0","msg":"","data":[{{"acctLv":"{lv}","posMode":"net_mode","perm":"read_only,trade"}}]}}"#
        ),
        None => r#"{"code":"0","msg":"","data":[{"posMode":"net_mode","perm":"read_only,trade"}]}"#
            .to_owned(),
    }
}
