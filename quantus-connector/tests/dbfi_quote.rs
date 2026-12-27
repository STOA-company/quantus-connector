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

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Observed, Price, Secret,
};
use quantus_connector::{
    AssetClass, Broker, BrokerConfig, ConnectorError, DbfiConfig, Instrument, Market, Mode,
    Product, Quote, ReadOnly, Scope, Venue,
};
use serde_json::Value;
use time::OffsetDateTime;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct CapturedRequest {
    request_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Clone)]
enum Reply {
    Raw(Vec<u8>),
    DisconnectBeforeHeaders,
}

struct LoopbackServer {
    origin: String,
    stop: Arc<AtomicBool>,
    handle: thread::JoinHandle<Result<Vec<CapturedRequest>, std::io::Error>>,
}

impl LoopbackServer {
    fn start(replies: Vec<Reply>) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || -> Result<Vec<CapturedRequest>, std::io::Error> {
            let mut captured = Vec::new();
            let mut index = 0usize;
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                        let request = read_http_request(&mut stream)?;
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

    fn finish(self) -> Result<Vec<CapturedRequest>, Box<dyn std::error::Error>> {
        self.stop.store(true, Ordering::Release);
        let captured = self.handle.join().map_err(|_| "server thread panicked")??;
        Ok(captured)
    }
}

fn pause(duration: Duration) {
    let (_tx, rx) = mpsc::channel::<()>();
    let _ = rx.recv_timeout(duration);
}

fn read_http_request(stream: &mut TcpStream) -> Result<CapturedRequest, std::io::Error> {
    let mut header_bytes = Vec::new();
    let mut byte = [0_u8; 1];
    while !header_bytes.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        header_bytes.extend_from_slice(&byte);
    }
    let header_text = String::from_utf8_lossy(&header_bytes).into_owned();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().unwrap_or_default().to_owned();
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
    let mut body = vec![0_u8; content_length];
    if content_length > 0 {
        stream.read_exact(&mut body)?;
    }
    Ok(CapturedRequest {
        request_line,
        headers,
        body,
    })
}

fn json_ok_reply(body: &str) -> Reply {
    Reply::Raw(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes(),
    )
}

fn status_reply(code: u16, reason: &str, body: &str) -> Reply {
    Reply::Raw(
        format!(
            "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes(),
    )
}

fn fixed_clock() -> Result<(FixedClock, UtcInstant), Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(1_763_769_600)?;
    let instant = UtcInstant::from_offset(dt)?;
    Ok((FixedClock(instant), instant))
}

fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

fn kr_scope(mode: Mode, product: Product, market: Market) -> Scope {
    Scope {
        venue: Venue::Dbfi,
        account_ref: "acct-paper-01".to_owned(),
        market,
        product,
        mode,
        request_id: "req-dbfi-01".to_owned(),
    }
}

fn kr_equity(
    symbol: &str,
    exchange: &str,
    currency: &str,
    product: Product,
) -> Result<Instrument, Box<dyn std::error::Error>> {
    Ok(Instrument {
        asset_class: AssetClass::Equity,
        product,
        market: Market::Kr,
        symbol: symbol.to_owned(),
        exchange: exchange.to_owned(),
        currency: Currency::new(currency)?,
    })
}

fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

#[test]
fn dbfi_quote_prpr_and_now_prc_wire_contract() -> TestResult {
    let (clock, expected_ts) = fixed_clock()?;
    let server = LoopbackServer::start(vec![
        json_ok_reply(r#"{"rsp_cd":"00000","rsp_msg":"OK","Out":{"Prpr":"72000"}}"#),
        json_ok_reply(r#"{"rsp_cd":"00000","rsp_msg":"OK","Out":{"NowPrc":"72000"}}"#),
    ])?;
    let token = Secret::new("synthetic-dbfi-bearer-secret".to_owned());
    let config = BrokerConfig::new()
        .with_dbfi(DbfiConfig::new(server.origin.clone()).with_access_token(token));
    let config_debug = format!("{config:?}");
    assert!(!config_debug.contains("synthetic-dbfi-bearer-secret"));

    let broker: Broker<ReadOnly> = Broker::read_only(config)?;
    let broker_debug = format!("{broker:?}");
    assert!(!broker_debug.contains("synthetic-dbfi-bearer-secret"));

    let scope = kr_scope(Mode::Paper, Product::Spot, Market::Kr);
    let instrument = kr_equity("005930", "KRX", "KRW", Product::Spot)?;
    let expected_quote = Quote {
        provider: Venue::Dbfi,
        market: Market::Kr,
        product: Product::Spot,
        symbol: "005930".to_owned(),
        price: Price::parse("72000", Currency::new("KRW")?)?,
        observed_at: expected_ts,
    };

    let rt = runtime()?;
    let first = rt.block_on(broker.quote(&scope, &instrument, &clock, deadline()?))?;
    let second = rt.block_on(broker.quote(&scope, &instrument, &clock, deadline()?))?;
    let captured = server.finish()?;

    assert_eq!(first, Observed::Known(expected_quote.clone()));
    assert_eq!(second, Observed::Known(expected_quote));
    assert_eq!(captured.len(), 2);

    for request in &captured {
        assert_eq!(
            request.request_line,
            "POST /api/v1/quote/kr-stock/inquiry/price HTTP/1.1"
        );
        assert_eq!(request.header("cont_yn"), Some("N"));
        assert_eq!(request.header("content-type"), Some("application/json"));
        assert_eq!(
            request.header("authorization"),
            Some("Bearer synthetic-dbfi-bearer-secret")
        );
        let parsed: Value = serde_json::from_slice(&request.body)?;
        assert_eq!(
            parsed,
            serde_json::json!({"In":{"InputCondMrktDivCode":"UJ","InputIscd1":"005930"}})
        );
    }
    Ok(())
}

#[test]
fn dbfi_quote_invalid_and_error_payloads_return_unknown_once() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let payloads = vec![
        json_ok_reply(r#"{"rsp_cd":"00000","Out":{}}"#),
        json_ok_reply(r#"{"rsp_cd":"00000","Out":{"Prpr":"0"}}"#),
        json_ok_reply(r#"{"rsp_cd":"00000","Out":{"Prpr":"-72000"}}"#),
        json_ok_reply(r#"{"rsp_cd":"00000","Out":{"Prpr":"not_a_price"}}"#),
        json_ok_reply(r#"{"rsp_cd":"00000","Out":{"Prpr":""}}"#),
        json_ok_reply(r#"{"rsp_cd":"IGW00121","Out":{"Prpr":"72000"}}"#),
        status_reply(503, "Service Unavailable", r#"{"rsp_cd":"IGW00999"}"#),
    ];
    let expected_count = payloads.len();
    let server = LoopbackServer::start(payloads)?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(DbfiConfig::new(server.origin.clone())))?;
    let scope = kr_scope(Mode::Demo, Product::Spot, Market::Kr);
    let instrument = kr_equity("005930", "KRX", "KRW", Product::Spot)?;
    let rt = runtime()?;

    for _ in 0..expected_count {
        let observed = rt.block_on(broker.quote(&scope, &instrument, &clock, deadline()?))?;
        assert!(matches!(observed, Observed::Unknown { .. }));
    }

    let captured = server.finish()?;
    assert_eq!(captured.len(), expected_count);
    Ok(())
}

#[test]
fn dbfi_quote_mid_body_and_pre_header_disconnect_never_retry() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let partial = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 96\r\nConnection: close\r\n\r\n{\"rsp_cd\":\"00000\",\"Out\":{\"Prpr\":\"72".to_vec();
    let server = LoopbackServer::start(vec![Reply::Raw(partial), Reply::DisconnectBeforeHeaders])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(DbfiConfig::new(server.origin.clone())))?;
    let scope = kr_scope(Mode::Paper, Product::Spot, Market::Kr);
    let instrument = kr_equity("005930", "KRX", "KRW", Product::Spot)?;
    let rt = runtime()?;

    let mid_body = rt.block_on(broker.quote(&scope, &instrument, &clock, deadline()?))?;
    assert!(matches!(mid_body, Observed::Unknown { .. }));

    let pre_header = rt.block_on(broker.quote(&scope, &instrument, &clock, deadline()?))?;
    assert!(matches!(pre_header, Observed::Unknown { .. }));

    pause(Duration::from_millis(40));
    let captured = server.finish()?;
    assert_eq!(captured.len(), 2);
    Ok(())
}

#[test]
fn dbfi_quote_rejects_unsupported_before_http_with_zero_requests() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let server = LoopbackServer::start(Vec::new())?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(DbfiConfig::new(server.origin.clone())))?;
    let rt = runtime()?;

    let cases = vec![
        (
            kr_scope(Mode::Paper, Product::Future, Market::Kr),
            kr_equity("005930", "KRX", "KRW", Product::Future)?,
        ),
        (
            kr_scope(Mode::Paper, Product::Option, Market::Kr),
            kr_equity("005930", "KRX", "KRW", Product::Option)?,
        ),
        (
            kr_scope(Mode::Paper, Product::Spot, Market::Kr),
            kr_equity("5930", "KRX", "KRW", Product::Spot)?,
        ),
        (
            kr_scope(Mode::Paper, Product::Spot, Market::Kr),
            kr_equity("00593A", "KRX", "KRW", Product::Spot)?,
        ),
        (
            kr_scope(Mode::Paper, Product::Spot, Market::Kr),
            kr_equity("005930", "NASDAQ", "KRW", Product::Spot)?,
        ),
        (
            kr_scope(Mode::Paper, Product::Spot, Market::Kr),
            kr_equity("005930", "KRX", "USD", Product::Spot)?,
        ),
        (
            kr_scope(Mode::Paper, Product::Spot, Market::Us),
            kr_equity("005930", "KRX", "KRW", Product::Spot)?,
        ),
        (
            kr_scope(Mode::Live, Product::Spot, Market::Kr),
            kr_equity("005930", "KRX", "KRW", Product::Spot)?,
        ),
    ];

    for (scope, instrument) in cases {
        let result = rt.block_on(broker.quote(&scope, &instrument, &clock, deadline()?));
        assert!(matches!(result, Err(ConnectorError::Unsupported { .. })));
    }

    let captured = server.finish()?;
    assert!(captured.is_empty());
    Ok(())
}
