use qb_http_client::{
    header::HeaderMap, Error, Method, NoRetry, ReadMethod, ReadRetry, StatusCode,
};
use qb_types::time::Deadline;
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::mpsc,
    thread,
    time::Duration,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;
#[derive(Clone, Copy)]
enum Scenario {
    Get,
    SlowHeaders,
    SlowBody,
    Retry,
    RetryBudget,
    Redirect307,
    Redirect308,
    Disconnect,
}

fn pause(duration: Duration) {
    let (_sender, receiver) = mpsc::channel::<()>();
    let _result = receiver.recv_timeout(duration);
}
fn server(scenario: Scenario) -> Result<(String, thread::JoinHandle<usize>), std::io::Error> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let handle = thread::spawn(move || {
        let mut attempts = 0;
        for _ in 0..100 {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    attempts += 1;
                    let _timeout = stream.set_read_timeout(Some(Duration::from_millis(200)));
                    let mut input = [0_u8; 4096];
                    let mut request: Vec<u8> = Vec::new();
                    let mut complete = false;
                    while let Ok(count) = stream.read(&mut input) {
                        if count == 0 {
                            break;
                        }
                        request.extend(input.iter().take(count).copied());
                        complete = if matches!(
                            scenario,
                            Scenario::Redirect307 | Scenario::Redirect308 | Scenario::Disconnect
                        ) {
                            request
                                .windows(b"\r\n\r\npayload".len())
                                .any(|part| part == b"\r\n\r\npayload")
                        } else {
                            request.windows(4).any(|part| part == b"\r\n\r\n")
                        };
                        if complete {
                            break;
                        }
                    }
                    assert!(complete);
                    match scenario {
                        Scenario::SlowHeaders => pause(Duration::from_millis(1800)),
                        Scenario::RetryBudget => pause(Duration::from_millis(700)),
                        Scenario::Get
                        | Scenario::SlowBody
                        | Scenario::Retry
                        | Scenario::Redirect307
                        | Scenario::Redirect308
                        | Scenario::Disconnect => {}
                    }
                    let response = match scenario {
                        Scenario::Disconnect => "",
                        Scenario::Redirect307 => "HTTP/1.1 307 Temporary Redirect\r\nLocation: /again\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        Scenario::Redirect308 => "HTTP/1.1 308 Permanent Redirect\r\nLocation: /again\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        Scenario::Retry | Scenario::RetryBudget if attempts == 1 => "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        Scenario::SlowBody => "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n",
                        Scenario::Get | Scenario::SlowHeaders | Scenario::Retry | Scenario::RetryBudget => "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    };
                    let _write = stream.write_all(response.as_bytes());
                    if matches!(scenario, Scenario::SlowBody) {
                        pause(Duration::from_millis(1800));
                        let _write = stream.write_all(b"ok");
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    pause(Duration::from_millis(5))
                }
                Err(_) => break,
            }
        }
        attempts
    });
    Ok((format!("http://{address}/path?private=secret"), handle))
}
fn deadline(ms: u64) -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_millis(ms)).ok_or("deadline overflow")
}
fn run(scenario: Scenario) -> TestResult {
    let (url, server) = server(scenario)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        match scenario {
            Scenario::Get
            | Scenario::SlowHeaders
            | Scenario::SlowBody
            | Scenario::Retry
            | Scenario::RetryBudget => {
                let client = ReadRetry::new().map_err(|_| "client failed")?;
                let result = client
                    .send(deadline(1000)?, ReadMethod::Get, &url, HeaderMap::new())
                    .await;
                match scenario {
                    Scenario::SlowHeaders | Scenario::RetryBudget => {
                        assert!(matches!(result, Err(Error::Deadline)))
                    }
                    Scenario::SlowBody => {
                        let mut response = result.map_err(|_| "response failed")?;
                        assert!(matches!(response.chunk().await, Err(Error::Deadline)));
                    }
                    Scenario::Get | Scenario::Retry => {
                        let mut response = result.map_err(|_| "response failed")?;
                        assert_eq!(response.status(), StatusCode::OK);
                        assert_eq!(
                            response.chunk().await.map_err(|_| "body failed")?,
                            Some(b"ok".to_vec())
                        );
                    }
                    Scenario::Redirect307 | Scenario::Redirect308 | Scenario::Disconnect => {
                        return Err("unexpected scenario")
                    }
                }
            }
            Scenario::Redirect307 | Scenario::Redirect308 | Scenario::Disconnect => {
                let client = NoRetry::new().map_err(|_| "client failed")?;
                let result = client
                    .send(
                        deadline(1000)?,
                        Method::POST,
                        &url,
                        HeaderMap::new(),
                        b"payload".to_vec(),
                    )
                    .await;
                match scenario {
                    Scenario::Redirect307 => assert_eq!(
                        result.map_err(|_| "request failed")?.status(),
                        StatusCode::TEMPORARY_REDIRECT
                    ),
                    Scenario::Redirect308 => assert_eq!(
                        result.map_err(|_| "request failed")?.status(),
                        StatusCode::PERMANENT_REDIRECT
                    ),
                    Scenario::Disconnect => assert!(matches!(result, Err(Error::Transport))),
                    Scenario::Get
                    | Scenario::SlowHeaders
                    | Scenario::SlowBody
                    | Scenario::Retry
                    | Scenario::RetryBudget => return Err("unexpected scenario"),
                }
            }
        }
        Ok::<(), &'static str>(())
    })?;
    let attempts = server.join().map_err(|_| "server thread failed")?;
    assert_eq!(
        attempts,
        if matches!(scenario, Scenario::Retry | Scenario::RetryBudget) {
            2
        } else {
            1
        }
    );
    Ok(())
}
#[test]
fn normal_get() -> TestResult {
    run(Scenario::Get)
}
#[test]
fn late_headers() -> TestResult {
    run(Scenario::SlowHeaders)
}
#[test]
fn late_body() -> TestResult {
    run(Scenario::SlowBody)
}
#[test]
fn transient_retry() -> TestResult {
    run(Scenario::Retry)
}
#[test]
fn retry_shares_deadline() -> TestResult {
    run(Scenario::RetryBudget)
}
#[test]
fn post_307_once() -> TestResult {
    run(Scenario::Redirect307)
}
#[test]
fn post_308_once() -> TestResult {
    run(Scenario::Redirect308)
}
#[test]
fn post_disconnect_once() -> TestResult {
    run(Scenario::Disconnect)
}

#[test]
fn keep_alive_reuses_connection() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/", listener.local_addr()?);
    let server = thread::spawn(move || -> Result<usize, std::io::Error> {
        let (mut stream, _) = listener.accept()?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        for _ in 0..2 {
            let mut request = Vec::new();
            let mut byte = [0_u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                stream.read_exact(&mut byte)?;
                request.extend_from_slice(&byte);
            }
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")?;
        }
        Ok(1)
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let client = ReadRetry::new().map_err(|_| "client failed")?;
        for ms in [1000, 2000] {
            let mut response = client
                .send(deadline(ms)?, ReadMethod::Get, &url, HeaderMap::new())
                .await
                .map_err(|_| "request failed")?;
            assert_eq!(
                response.chunk().await.map_err(|_| "body failed")?,
                Some(b"ok".to_vec())
            );
            assert_eq!(response.chunk().await.map_err(|_| "body failed")?, None);
        }
        Ok::<(), &'static str>(())
    })?;
    assert_eq!(server.join().map_err(|_| "server failed")??, 1);
    Ok(())
}

fn capture_host_once(
    pinned_host: Option<&str>,
    client_host: &str,
) -> Result<(String, Vec<String>), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let origin = format!("http://{address}");
    let server = thread::spawn(move || -> Result<Vec<String>, std::io::Error> {
        let (mut stream, _) = listener.accept()?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        let mut raw = Vec::new();
        let mut byte = [0_u8; 1];
        while !raw.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte)?;
            raw.extend_from_slice(&byte);
        }
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")?;
        let text = String::from_utf8_lossy(&raw);
        let hosts = text
            .lines()
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("host")
                    .then(|| value.trim().to_owned())
            })
            .collect();
        Ok(hosts)
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let client = match pinned_host {
            Some(host) => qb_http_client::OriginClient::with_host(&origin, host),
            None => qb_http_client::OriginClient::new(&origin),
        }
        .map_err(|_| "origin client failed")?;
        let mut headers = HeaderMap::new();
        headers.insert(
            qb_http_client::header::HOST,
            qb_http_client::header::HeaderValue::from_str(client_host)?,
        );
        let target: hyper::http::uri::PathAndQuery = "/api/health".parse()?;
        let response = client
            .send(
                deadline(2000)?,
                Method::GET,
                &target,
                headers,
                qb_http_client::Body::default(),
            )
            .await
            .map_err(|_| "origin send failed")?;
        assert_eq!(response.status(), StatusCode::OK);
        Ok::<(), Box<dyn std::error::Error>>(())
    })?;
    let hosts = server.join().map_err(|_| "server failed")??;
    Ok((address.to_string(), hosts))
}

#[test]
fn origin_client_host_override_and_default_behavior() -> TestResult {
    let (_, pinned) = capture_host_once(Some("dev.example.invalid:8200"), "attacker.invalid")?;
    assert_eq!(pinned, vec!["dev.example.invalid:8200".to_owned()]);
    let (_, ipv4) = capture_host_once(Some("203.0.113.40"), "attacker.invalid")?;
    assert_eq!(ipv4, vec!["203.0.113.40".to_owned()]);
    let (addr, default_hosts) = capture_host_once(None, "attacker.invalid")?;
    assert_eq!(default_hosts, vec![addr]);
    Ok(())
}

#[test]
fn origin_client_rejects_invalid_host_values() {
    let valid_253 = format!(
        "{}.{}.{}.{}",
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(61)
    );
    let invalid_254 = format!(
        "{}.{}.{}.{}",
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(62)
    );
    assert_eq!(valid_253.len(), 253);
    assert_eq!(invalid_254.len(), 254);
    assert!(qb_http_client::valid_origin_host(&valid_253));
    assert!(!qb_http_client::valid_origin_host(&invalid_254));
    let too_long = format!("{}.example.com", "a".repeat(245));
    for bad in [
        "",
        " ",
        "dev.example.com ",
        "dev.example.com/path",
        "@dev.example.com",
        "dev.example.com\\x",
        "a.example.com,b.example.com",
        "dev.example.com\r\nX-Inject: 1",
        "dev.example.com:0",
        "dev.example.com:08200",
        "dev.example.com:99999",
        "dev.example.com:",
        ":8200",
        "999.0.0.1",
        "1.2.3",
        "-bad.example.com",
        "bad-.example.com",
        ".bad.example.com",
        "bad.example.com.",
        "[::1]",
        invalid_254.as_str(),
        too_long.as_str(),
    ] {
        assert!(
            matches!(
                qb_http_client::OriginClient::with_host("http://127.0.0.1:8200", bad),
                Err(Error::Client)
            ),
            "expected invalid origin host to be rejected: {bad:?}"
        );
    }
    for good in [
        "dev.example.com",
        "dev.example.com:8200",
        "203.0.113.1",
        "203.0.113.1:8200",
        "localhost",
        valid_253.as_str(),
    ] {
        assert!(
            qb_http_client::OriginClient::with_host("http://127.0.0.1:8200", good).is_ok(),
            "expected valid origin host to be accepted: {good:?}"
        );
    }
}
