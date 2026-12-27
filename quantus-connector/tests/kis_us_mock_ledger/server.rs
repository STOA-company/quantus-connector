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
    KisAccount, KisConfig, KisCredentials, KisUsVenue, Market, Mode, Product, Scope, Venue,
};
use serde::Serialize;
use time::OffsetDateTime;

pub(crate) type TestResult = Result<(), Box<dyn std::error::Error>>;

pub(crate) const TEST_TOKEN: &str = "synthetic-kis-us-token-01";
pub(crate) const TEST_APP_KEY: &str = "synthetic-kis-us-appkey";
pub(crate) const TEST_APP_SECRET: &str = "synthetic-kis-us-appsecret";
pub(crate) const FIXED_UNIX_SECS: i64 = 1_793_376_000; // 2026-10-30T16:00:00Z (12:00 EDT)

#[derive(Debug, Clone, Serialize)]
pub(crate) struct KisUsCcnlWireRow {
    pub(crate) odno: String,
    pub(crate) pdno: String,
    pub(crate) ft_ord_qty: String,
    pub(crate) ft_ccld_qty: String,
    pub(crate) nccs_qty: String,
    pub(crate) ft_ccld_unpr3: String,
    pub(crate) rvse_cncl_dvsn: String,
    pub(crate) orgn_odno: String,
    pub(crate) ord_gno_brno: String,
    pub(crate) ord_dt: String,
    pub(crate) ord_tmd: String,
    pub(crate) ovrs_excg_cd: String,
    pub(crate) prcs_stat_name: String,
    pub(crate) rjct_rson: String,
}

impl KisUsCcnlWireRow {
    pub(crate) fn new(
        odno: &str,
        pdno: &str,
        ord_qty: &str,
        filled: &str,
        remaining: &str,
        rvse_cncl_dvsn: &str,
        ord_dt: &str,
    ) -> Self {
        Self {
            odno: odno.to_owned(),
            pdno: pdno.to_owned(),
            ft_ord_qty: ord_qty.to_owned(),
            ft_ccld_qty: filled.to_owned(),
            nccs_qty: remaining.to_owned(),
            ft_ccld_unpr3: "190.50".to_owned(),
            rvse_cncl_dvsn: rvse_cncl_dvsn.to_owned(),
            orgn_odno: String::new(),
            ord_gno_brno: "06010".to_owned(),
            ord_dt: ord_dt.to_owned(),
            ord_tmd: "130000".to_owned(),
            ovrs_excg_cd: "NASD".to_owned(),
            prcs_stat_name: "완료".to_owned(),
            rjct_rson: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct KisUsCcnlEnvelope {
    pub(crate) rt_cd: String,
    pub(crate) msg_cd: String,
    pub(crate) msg1: String,
    pub(crate) ctx_area_nk200: String,
    pub(crate) ctx_area_fk200: String,
    pub(crate) output: Vec<KisUsCcnlWireRow>,
}

impl KisUsCcnlEnvelope {
    pub(crate) fn ok(rows: Vec<KisUsCcnlWireRow>, nk200: &str, fk200: &str) -> Self {
        Self {
            rt_cd: "0".to_owned(),
            msg_cd: "MCA00000".to_owned(),
            msg1: "정상처리".to_owned(),
            ctx_area_nk200: nk200.to_owned(),
            ctx_area_fk200: fk200.to_owned(),
            output: rows,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct KisUsCashWireRow {
    pub(crate) crcy_cd: String,
    pub(crate) frcr_dncl_amt_2: String,
    pub(crate) frcr_drwg_psbl_amt_1: String,
}

impl KisUsCashWireRow {
    pub(crate) fn new(ccy: &str, deposit: &str, withdrawable: &str) -> Self {
        Self {
            crcy_cd: ccy.to_owned(),
            frcr_dncl_amt_2: deposit.to_owned(),
            frcr_drwg_psbl_amt_1: withdrawable.to_owned(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct KisUsHoldingWireRow {
    pub(crate) pdno: String,
    pub(crate) prdt_name: String,
    pub(crate) ovrs_excg_cd: String,
    pub(crate) prdt_type_cd: String,
    pub(crate) buy_crcy_cd: String,
    pub(crate) loan_dt: String,
    pub(crate) ccld_qty_smtl1: String,
    pub(crate) ord_psbl_qty1: String,
    pub(crate) avg_unpr3: String,
    pub(crate) ovrs_now_pric1: String,
    pub(crate) frcr_evlu_amt2: String,
}

impl KisUsHoldingWireRow {
    pub(crate) fn new(symbol: &str, exchange: &str, held: &str, sellable: &str) -> Self {
        Self {
            pdno: symbol.to_owned(),
            prdt_name: format!("Synthetic {symbol}"),
            ovrs_excg_cd: exchange.to_owned(),
            prdt_type_cd: "512".to_owned(),
            buy_crcy_cd: "USD".to_owned(),
            loan_dt: String::new(),
            ccld_qty_smtl1: held.to_owned(),
            ord_psbl_qty1: sellable.to_owned(),
            avg_unpr3: "100.00".to_owned(),
            ovrs_now_pric1: "120.50".to_owned(),
            frcr_evlu_amt2: "241.00".to_owned(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct KisPresentBalanceEnvelope {
    pub(crate) rt_cd: String,
    pub(crate) msg_cd: String,
    pub(crate) msg1: String,
    pub(crate) output1: Vec<KisUsHoldingWireRow>,
    pub(crate) output2: Vec<KisUsCashWireRow>,
}

impl KisPresentBalanceEnvelope {
    pub(crate) fn ok(holdings: Vec<KisUsHoldingWireRow>, cash: Vec<KisUsCashWireRow>) -> Self {
        Self {
            rt_cd: "0".to_owned(),
            msg_cd: "MCA00000".to_owned(),
            msg1: "정상처리".to_owned(),
            output1: holdings,
            output2: cash,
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

pub(crate) fn json_reply<T: Serialize>(
    payload: &T,
    tr_id: &str,
    tr_cont: Option<&str>,
) -> Result<Reply, Box<dyn std::error::Error>> {
    let body = serde_json::to_string(payload)?;
    let cont_line = match tr_cont {
        Some(v) => format!("tr_cont: {v}\r\n"),
        None => String::new(),
    };
    let raw = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\ntr_id: {tr_id}\r\n{cont_line}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    Ok(Reply::Raw(raw.into_bytes()))
}

pub(crate) struct UsLoopbackServer {
    pub(crate) origin: String,
    stop: Arc<AtomicBool>,
    handle: thread::JoinHandle<Result<Vec<CapturedRequest>, std::io::Error>>,
}

impl UsLoopbackServer {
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

pub(crate) fn us_config(origin: &str) -> KisConfig {
    KisConfig::new(
        origin,
        KisCredentials::new(
            Secret::new(TEST_TOKEN.to_owned()),
            Secret::new(TEST_APP_KEY.to_owned()),
            Secret::new(TEST_APP_SECRET.to_owned()),
        ),
        KisAccount::new("00000000", "01"),
    )
    .with_us_venue(KisUsVenue::Nasdaq)
}

pub(crate) fn us_scope(mode: Mode) -> Scope {
    Scope {
        venue: Venue::Kis,
        account_ref: "acct-kis-us-mock".to_owned(),
        market: Market::Us,
        product: Product::Spot,
        mode,
        request_id: "req-kis-us-01".to_owned(),
    }
}
