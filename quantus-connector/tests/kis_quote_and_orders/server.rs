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
    Currency, Secret,
};
use quantus_connector::{
    AssetClass, Instrument, KisAccount, KisConfig, KisCredentials, KisUsVenue, Market, Mode,
    Product, Scope, Venue,
};
use serde::Serialize;
use time::OffsetDateTime;

pub(crate) type TestResult = Result<(), Box<dyn std::error::Error>>;

pub(crate) const TEST_TOKEN: &str = "synthetic-kis-order-token-01";
pub(crate) const TEST_APP_KEY: &str = "synthetic-kis-order-appkey";
pub(crate) const TEST_APP_SECRET: &str = "synthetic-kis-order-appsecret";
pub(crate) const FIXED_UNIX_SECS: i64 = 1_795_320_000;

#[derive(Debug, Clone, Serialize)]
pub(crate) struct KisKrPriceEnvelope {
    pub(crate) rt_cd: String,
    pub(crate) msg_cd: String,
    pub(crate) msg1: String,
    pub(crate) output: serde_json::Value,
}

impl KisKrPriceEnvelope {
    pub(crate) fn ok(
        prpr: &str,
        temp_stop_yn: Option<&str>,
        iscd_stat_cls_code: Option<&str>,
    ) -> Self {
        let mut obj = serde_json::Map::new();
        obj.insert("stck_prpr".to_owned(), serde_json::json!(prpr));
        obj.insert("stck_sdpr".to_owned(), serde_json::json!("69000"));
        obj.insert("stck_mxpr".to_owned(), serde_json::json!("89700"));
        obj.insert("stck_llam".to_owned(), serde_json::json!("48300"));
        if let Some(temp) = temp_stop_yn {
            obj.insert("temp_stop_yn".to_owned(), serde_json::json!(temp));
        }
        if let Some(code) = iscd_stat_cls_code {
            obj.insert("iscd_stat_cls_code".to_owned(), serde_json::json!(code));
        }
        Self {
            rt_cd: "0".to_owned(),
            msg_cd: "MCA00000".to_owned(),
            msg1: "정상처리".to_owned(),
            output: serde_json::Value::Object(obj),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct KisOrderAckEnvelope {
    pub(crate) rt_cd: String,
    pub(crate) msg_cd: String,
    pub(crate) msg1: String,
    pub(crate) output: serde_json::Value,
}

impl KisOrderAckEnvelope {
    pub(crate) fn accepted(odno: &str) -> Self {
        Self {
            rt_cd: "0".to_owned(),
            msg_cd: "APBK0013".to_owned(),
            msg1: "주문 전송 완료".to_owned(),
            output: serde_json::json!({
                "KRX_FWDG_ORD_ORGNO": "06010",
                "ODNO": odno,
                "ORD_TMD": "090512"
            }),
        }
    }

    pub(crate) fn error(rt_cd: &str, msg_cd: &str) -> Self {
        Self {
            rt_cd: rt_cd.to_owned(),
            msg_cd: msg_cd.to_owned(),
            msg1: "error".to_owned(),
            output: serde_json::json!({}),
        }
    }
}

pub(crate) struct CapturedRequest {
    pub(crate) method: String,
    pub(crate) target: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl CapturedRequest {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

#[derive(Clone)]
pub(crate) enum Reply {
    Raw(Vec<u8>),
    DisconnectBeforeHeaders,
}

pub(crate) fn http_json_reply<T: Serialize>(
    status: u16,
    reason: &str,
    payload: &T,
    extra_headers: &str,
) -> Result<Reply, Box<dyn std::error::Error>> {
    let body = serde_json::to_string(payload)?;
    let raw = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    Ok(Reply::Raw(raw.into_bytes()))
}

pub(crate) struct OrderLoopbackServer {
    pub(crate) origin: String,
    stop: Arc<AtomicBool>,
    handle: thread::JoinHandle<Result<Vec<CapturedRequest>, std::io::Error>>,
}

impl OrderLoopbackServer {
    pub(crate) fn start(replies: Vec<Reply>) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || -> Result<Vec<CapturedRequest>, std::io::Error> {
            let mut captured = Vec::new();
            let mut idx = 0usize;
            while !stop_flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                        captured.push(read_request(&mut stream)?);
                        if let Some(reply) = replies.get(idx) {
                            match reply {
                                Reply::Raw(bytes) => {
                                    drop(stream.write_all(bytes));
                                    drop(stream.flush());
                                }
                                Reply::DisconnectBeforeHeaders => {}
                            }
                        }
                        idx += 1;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        let (_tx, rx) = mpsc::channel::<()>();
                        let _ = rx.recv_timeout(Duration::from_millis(5));
                    }
                    Err(e) => return Err(e),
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

    pub(crate) fn finish(self) -> Result<Vec<CapturedRequest>, Box<dyn std::error::Error>> {
        self.stop.store(true, Ordering::Release);
        let captured = self.handle.join().map_err(|_| "server thread panicked")??;
        Ok(captured)
    }
}

fn read_request(stream: &mut TcpStream) -> Result<CapturedRequest, std::io::Error> {
    let mut header_bytes = Vec::new();
    let mut byte = [0_u8; 1];
    while !header_bytes.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        header_bytes.extend_from_slice(&byte);
    }
    let text = String::from_utf8_lossy(&header_bytes);
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    let mut content_len = 0usize;
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            let trimmed = val.trim().to_owned();
            if name.eq_ignore_ascii_case("content-length") {
                if let Ok(len) = trimmed.parse::<usize>() {
                    content_len = len;
                }
            }
            headers.push((name.trim().to_ascii_lowercase(), trimmed));
        }
    }
    let mut body = vec![0_u8; content_len];
    if content_len > 0 {
        stream.read_exact(&mut body)?;
    }
    Ok(CapturedRequest {
        method,
        target,
        headers,
        body,
    })
}

pub(crate) fn fixed_clock() -> Result<(FixedClock, UtcInstant), Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(FIXED_UNIX_SECS)?;
    let instant = UtcInstant::from_offset(dt)?;
    Ok((FixedClock(instant), instant))
}

pub(crate) fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub(crate) fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub(crate) fn kis_config(origin: &str, us_venue: Option<KisUsVenue>) -> KisConfig {
    let cfg = KisConfig::new(
        origin,
        KisCredentials::new(
            Secret::new(TEST_TOKEN.to_owned()),
            Secret::new(TEST_APP_KEY.to_owned()),
            Secret::new(TEST_APP_SECRET.to_owned()),
        ),
        KisAccount::new("00000000", "01"),
    );
    match us_venue {
        Some(v) => cfg.with_us_venue(v),
        None => cfg,
    }
}

pub(crate) fn scope(market: Market, mode: Mode) -> Scope {
    Scope {
        venue: Venue::Kis,
        account_ref: "acct-kis-order-mock".to_owned(),
        market,
        product: Product::Spot,
        mode,
        request_id: "req-kis-order-01".to_owned(),
    }
}

pub(crate) fn kr_instrument(symbol: &str) -> Result<Instrument, Box<dyn std::error::Error>> {
    Ok(Instrument {
        asset_class: AssetClass::Equity,
        product: Product::Spot,
        market: Market::Kr,
        symbol: symbol.to_owned(),
        exchange: "KRX".to_owned(),
        currency: Currency::new("KRW")?,
    })
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct KrDailyRowWire {
    pub(crate) ord_dt: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) krx_fwdg_ord_orgno: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ord_gno_brno: Option<String>,
    pub(crate) odno: String,
    pub(crate) orgn_odno: String,
    pub(crate) pdno: String,
    pub(crate) ord_qty: String,
    pub(crate) tot_ccld_qty: String,
    pub(crate) rmn_qty: String,
    pub(crate) cncl_yn: String,
}

impl KrDailyRowWire {
    pub(crate) fn open(
        ord_dt: &str,
        odno: &str,
        pdno: &str,
        ord_qty: &str,
        filled: &str,
        remaining: &str,
        branch: Option<&str>,
    ) -> Self {
        Self {
            ord_dt: ord_dt.to_owned(),
            krx_fwdg_ord_orgno: branch.map(str::to_owned),
            ord_gno_brno: None,
            odno: odno.to_owned(),
            orgn_odno: String::new(),
            pdno: pdno.to_owned(),
            ord_qty: ord_qty.to_owned(),
            tot_ccld_qty: filled.to_owned(),
            rmn_qty: remaining.to_owned(),
            cncl_yn: "N".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct KrDailyEnvelopeWire {
    pub(crate) rt_cd: String,
    pub(crate) msg_cd: String,
    pub(crate) msg1: String,
    pub(crate) ctx_area_fk100: String,
    pub(crate) ctx_area_nk100: String,
    pub(crate) output1: Vec<KrDailyRowWire>,
    pub(crate) output2: serde_json::Value,
}

impl KrDailyEnvelopeWire {
    pub(crate) fn ok(rows: Vec<KrDailyRowWire>) -> Self {
        Self {
            rt_cd: "0".to_owned(),
            msg_cd: "MCA00000".to_owned(),
            msg1: "ok".to_owned(),
            ctx_area_fk100: String::new(),
            ctx_area_nk100: String::new(),
            output1: rows,
            output2: serde_json::json!({}),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct UsOpenRowWire {
    pub(crate) odno: String,
    pub(crate) pdno: String,
    pub(crate) ft_ord_qty: String,
    pub(crate) ft_ccld_qty: String,
    pub(crate) nccs_qty: String,
    pub(crate) rvse_cncl_dvsn: String,
    pub(crate) orgn_odno: String,
    pub(crate) ord_gno_brno: String,
    pub(crate) ord_dt: String,
    pub(crate) ord_tmd: String,
    pub(crate) ovrs_excg_cd: String,
}

impl UsOpenRowWire {
    pub(crate) fn row(
        odno: &str,
        pdno: &str,
        ord_qty: &str,
        filled: &str,
        remaining: &str,
        ord_dt: &str,
        excg: &str,
    ) -> Self {
        Self {
            odno: odno.to_owned(),
            pdno: pdno.to_owned(),
            ft_ord_qty: ord_qty.to_owned(),
            ft_ccld_qty: filled.to_owned(),
            nccs_qty: remaining.to_owned(),
            rvse_cncl_dvsn: "00".to_owned(),
            orgn_odno: String::new(),
            ord_gno_brno: "06010".to_owned(),
            ord_dt: ord_dt.to_owned(),
            ord_tmd: "130000".to_owned(),
            ovrs_excg_cd: excg.to_owned(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct UsOpenEnvelopeWire {
    pub(crate) rt_cd: String,
    pub(crate) msg_cd: String,
    pub(crate) msg1: String,
    pub(crate) ctx_area_nk200: String,
    pub(crate) ctx_area_fk200: String,
    pub(crate) output: Vec<UsOpenRowWire>,
}

impl UsOpenEnvelopeWire {
    pub(crate) fn ok(rows: Vec<UsOpenRowWire>) -> Self {
        Self {
            rt_cd: "0".to_owned(),
            msg_cd: "MCA00000".to_owned(),
            msg1: "ok".to_owned(),
            ctx_area_nk200: String::new(),
            ctx_area_fk200: String::new(),
            output: rows,
        }
    }
}
