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

use qb_http_client::{header::HeaderMap, Method, NoRetry, StatusCode};
use qb_types::{
    time::{Deadline, UtcInstant},
    Observed,
};
use quantus_connector::{collect_pages, CollectedPages, Page};
use serde::Deserialize;
use time::OffsetDateTime;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[derive(Deserialize)]
struct WirePage {
    items: Vec<String>,
    end: bool,
    next_cursor: Option<String>,
}

fn instant(secs: i64) -> Result<UtcInstant, Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(secs)?;
    Ok(UtcInstant::from_offset(dt)?)
}

fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

fn pause(duration: Duration) {
    let (_tx, rx) = mpsc::channel::<()>();
    let _ = rx.recv_timeout(duration);
}

fn read_request_target(stream: &mut TcpStream) -> Result<String, std::io::Error> {
    let mut raw = Vec::new();
    let mut byte = [0_u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        raw.extend_from_slice(&byte);
    }
    let text = String::from_utf8_lossy(&raw);
    let first_line = text.lines().next().unwrap_or_default();
    let target = first_line
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    Ok(target)
}

struct PageServer {
    origin: String,
    stop: Arc<AtomicBool>,
    handle: thread::JoinHandle<Result<Vec<String>, std::io::Error>>,
}

impl PageServer {
    fn start(replies: Vec<Vec<u8>>) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || -> Result<Vec<String>, std::io::Error> {
            let mut targets = Vec::new();
            let mut index = 0usize;
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                        targets.push(read_request_target(&mut stream)?);
                        if let Some(bytes) = replies.get(index) {
                            drop(stream.write_all(bytes));
                            drop(stream.flush());
                        }
                        index += 1;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        pause(Duration::from_millis(5));
                    }
                    Err(error) => return Err(error),
                }
            }
            Ok(targets)
        });
        Ok(Self {
            origin: format!("http://{address}"),
            stop,
            handle,
        })
    }

    fn finish(self) -> Result<Vec<String>, Box<dyn std::error::Error>> {
        self.stop.store(true, Ordering::Release);
        let targets = self.handle.join().map_err(|_| "server panicked")??;
        Ok(targets)
    }
}

fn ok_json_bytes(body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

async fn fetch_http_page(
    http: &NoRetry,
    origin: &str,
    cursor: Option<String>,
    observed_at: UtcInstant,
) -> Observed<Page<String>> {
    let target = match cursor {
        Some(next) => format!("/pages?cursor={next}"),
        None => "/pages".to_owned(),
    };
    let Ok(budget) = deadline() else {
        return Observed::Unknown {
            reason: "deadline_unavailable".to_owned(),
        };
    };
    let url = format!("{origin}{target}");
    let mut response = match http
        .send(budget, Method::GET, &url, HeaderMap::new(), Vec::new())
        .await
    {
        Ok(res) => res,
        Err(_) => {
            return Observed::Unknown {
                reason: "page_transport_error".to_owned(),
            };
        }
    };
    if response.status() != StatusCode::OK {
        return Observed::Unknown {
            reason: "page_non_ok".to_owned(),
        };
    }
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => bytes.extend_from_slice(&chunk),
            Ok(None) => break,
            Err(_) => {
                return Observed::Unknown {
                    reason: "page_body_truncated".to_owned(),
                };
            }
        }
    }
    let Ok(wire) = serde_json::from_slice::<WirePage>(&bytes) else {
        return Observed::Unknown {
            reason: "page_invalid_json".to_owned(),
        };
    };
    Observed::Known(Page {
        items: wire.items,
        end: wire.end,
        next_cursor: wire.next_cursor,
        observed_at,
    })
}

#[test]
fn collect_pages_merges_valid_multipage_sequence() -> TestResult {
    let t1 = instant(1_763_769_601)?;
    let t2 = instant(1_763_769_602)?;
    let t3 = instant(1_763_769_603)?;

    let result = runtime()?.block_on(collect_pages(5, |cursor| {
        let page = match cursor.as_deref() {
            None => Observed::Known(Page {
                items: vec!["a", "b"],
                end: false,
                next_cursor: Some("c1".to_owned()),
                observed_at: t1,
            }),
            Some("c1") => Observed::Known(Page {
                items: vec!["c"],
                end: false,
                next_cursor: Some("c2".to_owned()),
                observed_at: t2,
            }),
            Some("c2") => Observed::Known(Page {
                items: vec!["d", "e"],
                end: true,
                next_cursor: None,
                observed_at: t3,
            }),
            Some(_) => Observed::Unknown {
                reason: "unexpected_cursor".to_owned(),
            },
        };
        async move { page }
    }));

    assert_eq!(
        result,
        Observed::Known(CollectedPages {
            items: vec!["a", "b", "c", "d", "e"],
            pages_fetched: 3,
            last_observed_at: t3,
        })
    );
    Ok(())
}

#[test]
fn collect_pages_rejects_incomplete_empty_and_contradictory_pages() -> TestResult {
    let ts = instant(1_763_769_610)?;
    let rt = runtime()?;

    let missing_cursor: Observed<CollectedPages<u32>> = rt.block_on(collect_pages(5, |_| async {
        Observed::Known(Page {
            items: vec![1],
            end: false,
            next_cursor: None,
            observed_at: ts,
        })
    }));
    assert!(matches!(missing_cursor, Observed::Unknown { .. }));

    let empty_cursor: Observed<CollectedPages<u32>> = rt.block_on(collect_pages(5, |_| async {
        Observed::Known(Page {
            items: vec![1],
            end: false,
            next_cursor: Some("   ".to_owned()),
            observed_at: ts,
        })
    }));
    assert!(matches!(empty_cursor, Observed::Unknown { .. }));

    let contradictory: Observed<CollectedPages<u32>> = rt.block_on(collect_pages(5, |_| async {
        Observed::Known(Page {
            items: vec![1],
            end: true,
            next_cursor: Some("c1".to_owned()),
            observed_at: ts,
        })
    }));
    assert!(matches!(contradictory, Observed::Unknown { .. }));
    Ok(())
}

#[test]
fn collect_pages_rejects_cursor_cycle_and_page_limit() -> TestResult {
    let ts = instant(1_763_769_620)?;
    let rt = runtime()?;

    let mut calls = 0usize;
    let cycle: Observed<CollectedPages<&str>> = rt.block_on(collect_pages(10, |cursor| {
        calls += 1;
        let next = match cursor.as_deref() {
            None => "c1",
            Some("c1") => "c2",
            Some(_) => "c1",
        };
        async move {
            Observed::Known(Page {
                items: vec!["x"],
                end: false,
                next_cursor: Some(next.to_owned()),
                observed_at: ts,
            })
        }
    }));
    assert!(matches!(cycle, Observed::Unknown { .. }));
    assert_eq!(calls, 3);

    let mut limit_calls = 0usize;
    let over_limit: Observed<CollectedPages<usize>> = rt.block_on(collect_pages(2, |_| {
        limit_calls += 1;
        let next = format!("c{limit_calls}");
        async move {
            Observed::Known(Page {
                items: vec![1],
                end: false,
                next_cursor: Some(next),
                observed_at: ts,
            })
        }
    }));
    assert!(matches!(over_limit, Observed::Unknown { .. }));
    assert_eq!(limit_calls, 2);

    let zero_limit: Observed<CollectedPages<usize>> = rt.block_on(collect_pages(0, |_| async {
        Observed::Known(Page {
            items: vec![1],
            end: true,
            next_cursor: None,
            observed_at: ts,
        })
    }));
    assert!(matches!(zero_limit, Observed::Unknown { .. }));
    Ok(())
}

#[test]
fn collect_pages_over_loopback_http_success_and_page2_disconnect() -> TestResult {
    let ts = instant(1_763_769_630)?;
    let http = NoRetry::new().map_err(|_| "http client init failed")?;
    let rt = runtime()?;

    let ok_server = PageServer::start(vec![
        ok_json_bytes(r#"{"items":["p1-a","p1-b"],"end":false,"next_cursor":"p2"}"#),
        ok_json_bytes(r#"{"items":["p2-c"],"end":true,"next_cursor":null}"#),
    ])?;
    let ok_origin = ok_server.origin.clone();
    let ok_result = rt.block_on(collect_pages(5, |cursor| {
        fetch_http_page(&http, &ok_origin, cursor, ts)
    }));
    let ok_targets = ok_server.finish()?;
    assert_eq!(ok_targets, vec!["/pages", "/pages?cursor=p2"]);
    assert_eq!(
        ok_result,
        Observed::Known(CollectedPages {
            items: vec!["p1-a".to_owned(), "p1-b".to_owned(), "p2-c".to_owned()],
            pages_fetched: 2,
            last_observed_at: ts,
        })
    );

    let truncated_page2 = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 90\r\nConnection: close\r\n\r\n{\"items\":[\"p2-".to_vec();
    let fail_server = PageServer::start(vec![
        ok_json_bytes(r#"{"items":["p1-a"],"end":false,"next_cursor":"p2"}"#),
        truncated_page2,
    ])?;
    let fail_origin = fail_server.origin.clone();
    let fail_result = rt.block_on(collect_pages(5, |cursor| {
        fetch_http_page(&http, &fail_origin, cursor, ts)
    }));
    let fail_targets = fail_server.finish()?;
    assert_eq!(fail_targets, vec!["/pages", "/pages?cursor=p2"]);
    assert!(matches!(fail_result, Observed::Unknown { .. }));
    Ok(())
}
