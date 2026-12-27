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
    Secret,
};
use quantus_connector::{
    KisAccount, KisConfig, KisCredentials, Market, Mode, Product, Scope, Venue,
};
use serde::Serialize;
use time::OffsetDateTime;

pub(crate) type TestResult = Result<(), Box<dyn std::error::Error>>;

pub(crate) const TEST_TOKEN: &str = "synthetic-kis-access-token-daily";
pub(crate) const TEST_APP_KEY: &str = "synthetic-kis-appkey-001";
pub(crate) const TEST_APP_SECRET: &str = "synthetic-kis-appsecret-999";
pub(crate) const FIXED_UNIX_SECS: i64 = 1_795_320_000; // 2026-11-22T04:00:00Z (13:00 KST)

#[derive(Debug, Clone, Serialize)]
pub(crate) struct KisDailyWireRow {
    pub(crate) ord_dt: String,
    pub(crate) ord_gno_brno: String,
    pub(crate) odno: String,
    pub(crate) orgn_odno: String,
    pub(crate) ord_dvsn_name: String,
    pub(crate) sll_buy_dvsn_cd: String,
    pub(crate) sll_buy_dvsn_cd_name: String,
    pub(crate) pdno: String,
    pub(crate) prdt_name: String,
    pub(crate) ord_qty: String,
    pub(crate) ord_unpr: String,
    pub(crate) ord_tmd: String,
    pub(crate) tot_ccld_qty: String,
    pub(crate) avg_prvs: String,
    pub(crate) cncl_yn: String,
    pub(crate) ord_dvsn_cd: String,
    pub(crate) cncl_cfrm_qty: String,
    pub(crate) rmn_qty: String,
    pub(crate) rjct_qty: String,
}

impl KisDailyWireRow {
    pub(crate) fn new(
        ord_dt: &str,
        odno: &str,
        pdno: &str,
        ord_qty: &str,
        tot_ccld_qty: &str,
        rmn_qty: &str,
        cncl_yn: &str,
    ) -> Self {
        Self {
            ord_dt: ord_dt.to_owned(),
            ord_gno_brno: "06010".to_owned(),
            odno: odno.to_owned(),
            orgn_odno: String::new(),
            ord_dvsn_name: "지정가".to_owned(),
            sll_buy_dvsn_cd: "02".to_owned(),
            sll_buy_dvsn_cd_name: "매수".to_owned(),
            pdno: pdno.to_owned(),
            prdt_name: "Synthetic Equity".to_owned(),
            ord_qty: ord_qty.to_owned(),
            ord_unpr: "70000".to_owned(),
            ord_tmd: "090512".to_owned(),
            tot_ccld_qty: tot_ccld_qty.to_owned(),
            avg_prvs: "70000".to_owned(),
            cncl_yn: cncl_yn.to_owned(),
            ord_dvsn_cd: "00".to_owned(),
            cncl_cfrm_qty: "0".to_owned(),
            rmn_qty: rmn_qty.to_owned(),
            rjct_qty: "0".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct KisDailyEnvelope {
    pub(crate) rt_cd: String,
    pub(crate) msg_cd: String,
    pub(crate) msg1: String,
    pub(crate) ctx_area_fk100: String,
    pub(crate) ctx_area_nk100: String,
    pub(crate) output1: Vec<KisDailyWireRow>,
    pub(crate) output2: serde_json::Value,
}

impl KisDailyEnvelope {
    pub(crate) fn ok(rows: Vec<KisDailyWireRow>, fk100: &str, nk100: &str) -> Self {
        Self {
            rt_cd: "0".to_owned(),
            msg_cd: "MCA00000".to_owned(),
            msg1: "정상처리 되었습니다.".to_owned(),
            ctx_area_fk100: fk100.to_owned(),
            ctx_area_nk100: nk100.to_owned(),
            output1: rows,
            output2: serde_json::json!({}),
        }
    }
}

pub(crate) struct CapturedRequest {
    pub(crate) method: String,
    pub(crate) target: String,
    pub(crate) headers: Vec<(String, String)>,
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

pub(crate) fn ok_page_reply(
    envelope: &KisDailyEnvelope,
    tr_cont: Option<&str>,
) -> Result<Reply, Box<dyn std::error::Error>> {
    let body = serde_json::to_string(envelope)?;
    let cont_line = match tr_cont {
        Some(val) => format!("tr_cont: {val}\r\n"),
        None => String::new(),
    };
    let raw = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\ntr_id: VTTC8001R\r\n{cont_line}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    Ok(Reply::Raw(raw.into_bytes()))
}

pub(crate) fn redirect_reply(status: u16, location: &str) -> Reply {
    Reply::Raw(
        format!(
            "HTTP/1.1 {status} Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes(),
    )
}

pub(crate) struct KisLoopbackServer {
    pub(crate) origin: String,
    stop: Arc<AtomicBool>,
    handle: thread::JoinHandle<Result<Vec<CapturedRequest>, std::io::Error>>,
}

impl KisLoopbackServer {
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
                        pause(Duration::from_millis(5));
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
    let mut raw = Vec::new();
    let mut byte = [0_u8; 1];
    while !raw.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte)?;
        raw.extend_from_slice(&byte);
    }
    let text = String::from_utf8_lossy(&raw);
    let mut lines = text.split("\r\n");
    let first = lines.next().unwrap_or_default();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, val)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), val.trim().to_owned()));
        }
    }
    Ok(CapturedRequest {
        method,
        target,
        headers,
    })
}

pub(crate) fn pause(duration: Duration) {
    let (_tx, rx) = mpsc::channel::<()>();
    let _ = rx.recv_timeout(duration);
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

pub(crate) fn kis_config(origin: &str) -> KisConfig {
    KisConfig::new(
        origin,
        KisCredentials::new(
            Secret::new(TEST_TOKEN.to_owned()),
            Secret::new(TEST_APP_KEY.to_owned()),
            Secret::new(TEST_APP_SECRET.to_owned()),
        ),
        KisAccount::new("00000000", "01"),
    )
}

pub(crate) fn kr_scope(mode: Mode) -> Scope {
    Scope {
        venue: Venue::Kis,
        account_ref: "acct-kis-kr-mock".to_owned(),
        market: Market::Kr,
        product: Product::Spot,
        mode,
        request_id: "req-daily-01".to_owned(),
    }
}
