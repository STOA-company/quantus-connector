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

use hmac::{Hmac, Mac};
use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Money, Observed, Secret,
};
use quantus_connector::{
    AssetBalance, AvailableBalanceSemantics, BalanceSnapshot, BinanceConfig, BinanceCredentials,
    Broker, BrokerConfig, ConnectorError, Market, Mode, Product, Scope, Venue,
};
use sha2::Sha256;
use time::OffsetDateTime;

type TestResult = Result<(), Box<dyn std::error::Error>>;
type HmacSha256 = Hmac<Sha256>;

const TEST_API_KEY: &str = "synthetic-binance-api-key-001";
const TEST_SECRET: &str = "synthetic-binance-hmac-secret-999";
const FIXED_UNIX_SECS: i64 = 1_763_769_600;
const EXPECTED_TIMESTAMP_MS: &str = "1763769600000";

struct CapturedRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    signature_valid: bool,
    api_key_valid: bool,
    timestamp_valid: bool,
}

#[derive(Clone)]
enum Reply {
    Raw(Vec<u8>),
    DisconnectBeforeHeaders,
}

struct SignedLoopbackServer {
    origin: String,
    stop: Arc<AtomicBool>,
    handle: thread::JoinHandle<Result<Vec<CapturedRequest>, std::io::Error>>,
}

impl SignedLoopbackServer {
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
                        let request = read_and_verify_request(&mut stream)?;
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

fn read_and_verify_request(stream: &mut TcpStream) -> Result<CapturedRequest, std::io::Error> {
    let mut header_bytes = Vec::new();
    let mut byte = [0_u8; 1];
    while !header_bytes.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        header_bytes.extend_from_slice(&byte);
    }
    let header_text = String::from_utf8_lossy(&header_bytes).into_owned();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();

    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }

    let api_key_valid = headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("x-mbx-apikey") && v == TEST_API_KEY);
    let (signature_valid, timestamp_valid) = verify_signed_query(&target);

    Ok(CapturedRequest {
        method,
        target,
        headers,
        signature_valid,
        api_key_valid,
        timestamp_valid,
    })
}

fn verify_signed_query(target: &str) -> (bool, bool) {
    let Some((_, query)) = target.split_once('?') else {
        return (false, false);
    };
    let mut unsigned_parts = Vec::new();
    let mut received_sig = None;
    let mut timestamp_valid = false;
    for pair in query.split('&') {
        if let Some((key, value)) = pair.split_once('=') {
            if key == "signature" {
                received_sig = Some(value);
            } else {
                if key == "timestamp" && value == EXPECTED_TIMESTAMP_MS {
                    timestamp_valid = true;
                }
                unsigned_parts.push(pair);
            }
        }
    }
    let Some(sig) = received_sig else {
        return (false, timestamp_valid);
    };
    let unsigned = unsigned_parts.join("&");
    let Ok(mut mac) = HmacSha256::new_from_slice(TEST_SECRET.as_bytes()) else {
        return (false, timestamp_valid);
    };
    mac.update(unsigned.as_bytes());
    let expected = hex::encode(mac.finalize().into_bytes());
    (sig == expected, timestamp_valid)
}

fn http_reply(code: u16, reason: &str, body: &str) -> Reply {
    Reply::Raw(
        format!(
            "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes(),
    )
}

fn fixed_clock() -> Result<(FixedClock, UtcInstant), Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(FIXED_UNIX_SECS)?;
    let instant = UtcInstant::from_offset(dt)?;
    Ok((FixedClock(instant), instant))
}

fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

fn credentials() -> BinanceCredentials {
    BinanceCredentials::new(
        Secret::new(TEST_API_KEY.to_owned()),
        Secret::new(TEST_SECRET.to_owned()),
    )
}

fn binance_scope(product: Product, market: Market, mode: Mode) -> Scope {
    Scope {
        venue: Venue::Binance,
        account_ref: "acct-binance-demo".to_owned(),
        market,
        product,
        mode,
        request_id: "req-binance-01".to_owned(),
    }
}

fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

#[test]
fn binance_spot_balance_verifies_hmac_redaction_and_semantics() -> TestResult {
    let (clock, expected_ts) = fixed_clock()?;
    let server = SignedLoopbackServer::start(vec![http_reply(
        200,
        "OK",
        r#"{"balances":[{"asset":"USDT","free":"1000.25","locked":"12.50"},{"asset":"BTC","free":"0","locked":"0"}]}"#,
    )])?;

    let creds = credentials();
    let creds_debug = format!("{creds:?}");
    assert!(!creds_debug.contains(TEST_API_KEY));
    assert!(!creds_debug.contains(TEST_SECRET));

    let cfg = BrokerConfig::new()
        .with_binance(BinanceConfig::new(creds).with_spot_base_url(server.origin.clone()));
    let cfg_debug = format!("{cfg:?}");
    assert!(!cfg_debug.contains(TEST_API_KEY));
    assert!(!cfg_debug.contains(TEST_SECRET));

    let broker = Broker::read_only(cfg)?;
    let scope = binance_scope(Product::Spot, Market::Crypto, Mode::Paper);
    let observed = runtime()?.block_on(broker.balances(&scope, &clock, deadline()?))?;
    let captured = server.finish()?;

    assert_eq!(captured.len(), 1);
    let req = captured.first().ok_or("missing request")?;
    assert_eq!(req.method, "GET");
    assert!(req.target.starts_with("/api/v3/account?"));
    assert!(req.api_key_valid);
    assert!(req.timestamp_valid);
    assert!(req.signature_valid);
    assert!(req.headers.iter().all(|(_, v)| !v.contains(TEST_SECRET)));

    let usdt = Currency::new("USDT")?;
    assert_eq!(
        observed,
        Observed::Known(BalanceSnapshot {
            provider: Venue::Binance,
            market: Market::Crypto,
            product: Product::Spot,
            entries: vec![AssetBalance {
                asset: usdt.clone(),
                free: Money::parse("1000.25", usdt.clone())?,
                locked: Money::parse("12.50", usdt)?,
            }],
            available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
            observed_at: expected_ts,
        })
    );
    Ok(())
}

#[test]
fn binance_linear_balance_uses_bare_array_and_checked_sub() -> TestResult {
    let (clock, expected_ts) = fixed_clock()?;
    let server = SignedLoopbackServer::start(vec![http_reply(
        200,
        "OK",
        r#"[{"asset":"USDT","balance":"1000.0","availableBalance":"800.0"},{"asset":"BNB","balance":"0","availableBalance":"0"}]"#,
    )])?;
    let broker = Broker::read_only(BrokerConfig::new().with_binance(
        BinanceConfig::new(credentials()).with_linear_base_url(server.origin.clone()),
    ))?;

    let scope = binance_scope(Product::Linear, Market::Crypto, Mode::Demo);
    let observed = runtime()?.block_on(broker.balances(&scope, &clock, deadline()?))?;
    let captured = server.finish()?;

    assert_eq!(captured.len(), 1);
    let req = captured.first().ok_or("missing request")?;
    assert_eq!(req.method, "GET");
    assert!(req.target.starts_with("/fapi/v2/balance?"));
    assert!(req.api_key_valid);
    assert!(req.timestamp_valid);
    assert!(req.signature_valid);

    let usdt = Currency::new("USDT")?;
    assert_eq!(
        observed,
        Observed::Known(BalanceSnapshot {
            provider: Venue::Binance,
            market: Market::Crypto,
            product: Product::Linear,
            entries: vec![AssetBalance {
                asset: usdt.clone(),
                free: Money::parse("800.0", usdt.clone())?,
                locked: Money::parse("200.0", usdt)?,
            }],
            available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
            observed_at: expected_ts,
        })
    );
    Ok(())
}

#[test]
fn binance_malformed_error_and_disconnect_responses_return_unknown() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let partial = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 90\r\nConnection: close\r\n\r\n{\"balances\":[{\"asset\":\"US".to_vec();
    let spot_server = SignedLoopbackServer::start(vec![
        http_reply(200, "OK", r#"{"makerCommission":15}"#),
        http_reply(
            200,
            "OK",
            r#"{"balances":[{"asset":"USDT","free":"-1.0","locked":"0"}]}"#,
        ),
        http_reply(
            200,
            "OK",
            r#"{"balances":[{"asset":"USDT","free":"bad","locked":"0"}]}"#,
        ),
        http_reply(
            401,
            "Unauthorized",
            r#"{"code":-2014,"msg":"API-key format invalid."}"#,
        ),
        http_reply(
            401,
            "Unauthorized",
            r#"{"code":-2015,"msg":"Invalid API-key, IP, or permissions."}"#,
        ),
        http_reply(
            429,
            "Too Many Requests",
            r#"{"code":-1003,"msg":"Too many requests."}"#,
        ),
        http_reply(500, "Internal Server Error", r#"{"msg":"internal"}"#),
        http_reply(200, "OK", r#"{"code":-2015,"msg":"Error with 200 status"}"#),
        Reply::Raw(partial),
        Reply::DisconnectBeforeHeaders,
    ])?;
    let linear_server = SignedLoopbackServer::start(vec![
        http_reply(200, "OK", r#"{"balances":[]}"#),
        http_reply(
            200,
            "OK",
            r#"[{"asset":"USDT","balance":"100.0","availableBalance":"120.0"}]"#,
        ),
        http_reply(
            200,
            "OK",
            r#"[{"asset":"USDT","balance":"-10.0","availableBalance":"0"}]"#,
        ),
    ])?;
    let broker = Broker::read_only(
        BrokerConfig::new().with_binance(
            BinanceConfig::new(credentials())
                .with_spot_base_url(spot_server.origin.clone())
                .with_linear_base_url(linear_server.origin.clone()),
        ),
    )?;
    let rt = runtime()?;
    let spot_scope = binance_scope(Product::Spot, Market::Crypto, Mode::Paper);
    let linear_scope = binance_scope(Product::Linear, Market::Crypto, Mode::Paper);

    for _ in 0..10 {
        let obs = rt.block_on(broker.balances(&spot_scope, &clock, deadline()?))?;
        assert!(matches!(obs, Observed::Unknown { .. }));
    }
    for _ in 0..3 {
        let obs = rt.block_on(broker.balances(&linear_scope, &clock, deadline()?))?;
        assert!(matches!(obs, Observed::Unknown { .. }));
    }

    assert_eq!(spot_server.finish()?.len(), 10);
    assert_eq!(linear_server.finish()?.len(), 3);
    Ok(())
}

#[test]
fn binance_rejects_unsupported_before_http_with_zero_requests() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let server = SignedLoopbackServer::start(Vec::new())?;
    let broker = Broker::read_only(BrokerConfig::new().with_binance(
        BinanceConfig::new(credentials()).with_spot_base_url(server.origin.clone()),
    ))?;
    let rt = runtime()?;

    for scope in [
        binance_scope(Product::Option, Market::Crypto, Mode::Paper),
        binance_scope(Product::Future, Market::Crypto, Mode::Paper),
        binance_scope(Product::Linear, Market::Crypto, Mode::Paper),
        binance_scope(Product::Spot, Market::Kr, Mode::Paper),
        binance_scope(Product::Spot, Market::Crypto, Mode::Live),
    ] {
        let result = rt.block_on(broker.balances(&scope, &clock, deadline()?));
        assert!(matches!(result, Err(ConnectorError::Unsupported { .. })));
    }

    assert!(server.finish()?.is_empty());
    Ok(())
}
