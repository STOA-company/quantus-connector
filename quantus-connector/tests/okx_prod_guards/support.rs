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

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Money, Secret,
};
use quantus_connector::{
    okx_batch_fingerprint, okx_cancel_fingerprint, okx_order_fingerprint, ApprovalRecord,
    IntentKey, Market, Mode, OkxApiKeyCredentials, OkxAuthProfile, OkxBrokerCode,
    OkxCancelOrderRequest, OkxConfig, OkxNewOrderRequest, OkxOrderClient, OkxOrderMarketSpec,
    OkxOrderType, OkxPosSide, OkxRwaOrderSpec, OkxSpotTgtCcy, OkxSwapMarginMode, OkxWriteGuard,
    OrderSide, PolicySnapshot, Product, Scope, Venue,
};
use rust_decimal::Decimal;
use time::OffsetDateTime;

pub type TestResult = Result<(), Box<dyn std::error::Error>>;

pub const BASE_TS: i64 = 1_763_769_600;
pub const TEST_BROKER_CODE: &str = "PRODBRK01";

#[derive(Debug, Clone)]
pub struct CapturedHttp {
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub raw_body: Vec<u8>,
}

impl CapturedHttp {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

pub struct MockLoopback {
    pub origin: String,
    stop: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<CapturedHttp>>>,
    handle: thread::JoinHandle<Result<(), std::io::Error>>,
}

impl MockLoopback {
    pub fn start(replies: Vec<(u16, String)>) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_ref = Arc::clone(&seen);
        let mut queue = VecDeque::from(replies);

        let handle = thread::spawn(move || -> Result<(), std::io::Error> {
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                        let req = read_http(&mut stream)?;
                        {
                            let mut guard = seen_ref
                                .lock()
                                .map_err(|_| std::io::Error::other("seen lock poisoned"))?;
                            guard.push(req);
                        }
                        if let Some((status, body)) = queue.pop_front() {
                            let raw = format!(
                                "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            drop(stream.write_all(raw.as_bytes()));
                            drop(stream.flush());
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        let (_tx, rx) = mpsc::channel::<()>();
                        let _ = rx.recv_timeout(Duration::from_millis(5));
                    }
                    Err(err) => return Err(err),
                }
            }
            Ok(())
        });
        Ok(Self {
            origin: format!("http://{addr}"),
            stop,
            seen,
            handle,
        })
    }

    pub fn finish(self) -> Result<Vec<CapturedHttp>, Box<dyn std::error::Error>> {
        self.stop.store(true, Ordering::Release);
        self.handle.join().map_err(|_| "mock server panicked")??;
        let guard = self.seen.lock().map_err(|_| "seen lock poisoned")?;
        Ok(guard.clone())
    }
}

fn read_http(stream: &mut TcpStream) -> Result<CapturedHttp, std::io::Error> {
    let mut header_bytes = Vec::new();
    let mut byte = [0_u8; 1];
    while !header_bytes.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        header_bytes.extend_from_slice(&byte);
    }
    let text = String::from_utf8_lossy(&header_bytes).into_owned();
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let mut parts = first.split_whitespace();
    let _method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    let mut len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let trimmed = v.trim().to_owned();
            if k.eq_ignore_ascii_case("content-length") {
                if let Ok(parsed) = trimmed.parse::<usize>() {
                    len = parsed;
                }
            }
            headers.push((k.trim().to_ascii_lowercase(), trimmed));
        }
    }
    let mut raw_body = vec![0_u8; len];
    if len > 0 {
        stream.read_exact(&mut raw_body)?;
    }
    Ok(CapturedHttp {
        path,
        headers,
        raw_body,
    })
}

pub fn instant(secs: i64) -> Result<UtcInstant, Box<dyn std::error::Error>> {
    Ok(UtcInstant::from_offset(
        OffsetDateTime::from_unix_timestamp(secs)?,
    )?)
}

pub fn clock_at(secs: i64) -> Result<FixedClock, Box<dyn std::error::Error>> {
    Ok(FixedClock(instant(secs)?))
}

pub fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub fn dec(raw: &str) -> Result<Decimal, Box<dyn std::error::Error>> {
    Ok(Decimal::from_str_exact(raw)?)
}

pub fn scope(product: Product, mode: Mode) -> Scope {
    Scope {
        venue: Venue::Okx,
        account_ref: "acct-prod-01".to_owned(),
        market: Market::Crypto,
        product,
        mode,
        request_id: "req-prod-01".to_owned(),
    }
}

pub fn intent_key(inst_id: &str, side: OrderSide, leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: "round-prod-01".to_owned(),
        account_id: "acct-prod-01".to_owned(),
        strategy_run_id: "strat-prod-01".to_owned(),
        instrument_id: inst_id.to_owned(),
        side,
        leg_seq,
    }
}

pub fn policy(
    sc: &Scope,
    max_notional: &str,
    expires_unix: i64,
) -> Result<PolicySnapshot, Box<dyn std::error::Error>> {
    Ok(PolicySnapshot {
        account_id: sc.account_ref.clone(),
        venue: sc.venue,
        market: sc.market,
        product: sc.product,
        mode: sc.mode,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        generation: 1,
        max_notional: Money::parse(max_notional, Currency::new("USDT")?)?,
        expires_at: instant(expires_unix)?,
    })
}

pub fn approval_single(
    sc: &Scope,
    key: &IntentKey,
    req: &OkxNewOrderRequest,
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    Ok(ApprovalRecord {
        intent_key: key.clone(),
        fingerprint: okx_order_fingerprint(sc, req)?,
        generation: 1,
        approval_ref: "app-single-01".to_owned(),
        approved_at: instant(BASE_TS)?,
    })
}

pub fn approval_batch(
    sc: &Scope,
    key: &IntentKey,
    reqs: &[OkxNewOrderRequest],
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    Ok(ApprovalRecord {
        intent_key: key.clone(),
        fingerprint: okx_batch_fingerprint(sc, reqs)?,
        generation: 1,
        approval_ref: "app-batch-01".to_owned(),
        approved_at: instant(BASE_TS)?,
    })
}

pub fn approval_cancel(
    sc: &Scope,
    key: &IntentKey,
    req: &OkxCancelOrderRequest,
) -> Result<ApprovalRecord, Box<dyn std::error::Error>> {
    Ok(ApprovalRecord {
        intent_key: key.clone(),
        fingerprint: okx_cancel_fingerprint(sc, req)?,
        generation: 1,
        approval_ref: "app-cancel-01".to_owned(),
        approved_at: instant(BASE_TS)?,
    })
}

pub fn make_guard<'a>(
    pol: &'a PolicySnapshot,
    app: &'a ApprovalRecord,
    key: &'a IntentKey,
    sc: &'a Scope,
) -> OkxWriteGuard<'a> {
    OkxWriteGuard {
        policy: pol,
        approval: app,
        intent_key: key,
        scope: sc,
    }
}

pub fn api_order_client(origin: &str) -> Result<OkxOrderClient, Box<dyn std::error::Error>> {
    let auth = OkxAuthProfile::ApiKey(OkxApiKeyCredentials::new(
        Secret::new("synth-key".to_owned()),
        Secret::new("synth-secret".to_owned()),
        Secret::new("synth-pass".to_owned()),
    ));
    let cfg =
        OkxConfig::new(origin, auth).with_broker_code(OkxBrokerCode::parse(TEST_BROKER_CODE)?);
    Ok(OkxOrderClient::new(cfg)?)
}

pub fn swap_req(
    inst_id: &str,
    sz: &str,
    px: &str,
    cl_ord_id: Option<&str>,
    rwa_spec: Option<OkxRwaOrderSpec>,
) -> Result<OkxNewOrderRequest, Box<dyn std::error::Error>> {
    Ok(OkxNewOrderRequest {
        inst_id: inst_id.to_owned(),
        market_spec: OkxOrderMarketSpec::Swap {
            margin_mode: OkxSwapMarginMode::Cross,
            reduce_only: false,
            pos_side: Some(OkxPosSide::Net),
        },
        side: OrderSide::Buy,
        order_type: OkxOrderType::Limit,
        sz: dec(sz)?,
        px: Some(dec(px)?),
        market_reference_px: None,
        cl_ord_id: cl_ord_id.map(str::to_owned),
        attach_algo_ords: Vec::new(),
        caller_tag_override: None,
        rwa_spec,
    })
}

pub fn spot_req(
    side: OrderSide,
    order_type: OkxOrderType,
    sz: &str,
    px: Option<&str>,
    tgt_ccy: Option<OkxSpotTgtCcy>,
    cl_ord_id: Option<&str>,
) -> Result<OkxNewOrderRequest, Box<dyn std::error::Error>> {
    Ok(OkxNewOrderRequest {
        inst_id: "BTC-USDT".to_owned(),
        market_spec: OkxOrderMarketSpec::Spot { tgt_ccy },
        side,
        order_type,
        sz: dec(sz)?,
        px: px.map(dec).transpose()?,
        market_reference_px: None,
        cl_ord_id: cl_ord_id.map(str::to_owned),
        attach_algo_ords: Vec::new(),
        caller_tag_override: None,
        rwa_spec: None,
    })
}
