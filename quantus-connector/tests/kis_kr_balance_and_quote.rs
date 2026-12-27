//! Loopback and host-pinning tests proving KIS domestic (`Market::Kr`) balance (`VTTC8434R`)
//! and KR quote (`005930`, `FHKST01010100`) pass together on `Broker<ReadOnly>`.
use std::{
    io::{BufRead, BufReader, Write},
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
    Currency, Money, Observed, Price, Secret,
};
use quantus_connector::{
    AssetClass, AvailableBalanceSemantics, BalanceSnapshot, Broker, BrokerConfig, ConnectorError,
    Instrument, KisAccount, KisConfig, KisCredentials, KisOrderClient, Market, Mode, Product,
    ReadOnly, Scope, Venue,
};
use time::OffsetDateTime;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const EXPECTED_KR_BALANCE_TARGET: &str = "/uapi/domestic-stock/v1/trading/inquire-balance?CANO=00000000&ACNT_PRDT_CD=01&AFHR_FLPR_YN=N&OFL_YN=&INQR_DVSN=02&UNPR_DVSN=01&FUND_STTL_ICLD_YN=N&FNCG_AMT_AUTO_RDPT_YN=N&PRCS_DVSN=00&CTX_AREA_FK100=&CTX_AREA_NK100=";
const EXPECTED_KR_QUOTE_TARGET: &str =
    "/uapi/domestic-stock/v1/quotations/inquire-price?FID_COND_MRKT_DIV_CODE=J&FID_INPUT_ISCD=005930";
const KIS_VTS_ORIGIN: &str = "https://openapivts.koreainvestment.com:29443";
const FORBIDDEN_HOST_REASON: &str = "kis_kr_balance_forbidden_origin_host";

struct CapturedReq {
    method: String,
    target: String,
    tr_id: Option<String>,
}

struct KisKrLoopback {
    origin: String,
    stop: Arc<AtomicBool>,
    handle: thread::JoinHandle<Result<Vec<CapturedReq>, std::io::Error>>,
}

impl KisKrLoopback {
    fn start(bodies: Vec<String>) -> Result<Self, std::io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || -> Result<Vec<CapturedReq>, std::io::Error> {
            let (mut captured, mut idx) = (Vec::new(), 0usize);
            while !stop_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                        captured.push(read_req(&stream)?);
                        if let Some(body) = bodies.get(idx) {
                            let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                            drop(stream.write_all(resp.as_bytes()));
                            drop(stream.flush());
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
            origin: format!("http://{addr}"),
            stop,
            handle,
        })
    }

    fn finish(self) -> Result<Vec<CapturedReq>, Box<dyn std::error::Error>> {
        self.stop.store(true, Ordering::Release);
        Ok(self.handle.join().map_err(|_| "server panicked")??)
    }
}

fn read_req(stream: &TcpStream) -> Result<CapturedReq, std::io::Error> {
    let mut reader = BufReader::new(stream);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let mut tr_id = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("tr_id") {
                tr_id = Some(v.trim().to_owned());
            }
        }
    }
    Ok(CapturedReq {
        method,
        target,
        tr_id,
    })
}

fn harness(
) -> Result<(FixedClock, UtcInstant, tokio::runtime::Runtime, Deadline), Box<dyn std::error::Error>>
{
    let ts = UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(1_795_320_000)?)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let deadline = Deadline::after(Duration::from_secs(3)).ok_or("deadline")?;
    Ok((FixedClock(ts), ts, rt, deadline))
}

fn kis_creds() -> KisCredentials {
    KisCredentials::new(
        Secret::new("synth-kis-kr-token".to_owned()),
        Secret::new("synth-kis-kr-appkey".to_owned()),
        Secret::new("synth-kis-kr-appsec".to_owned()),
    )
}

fn kis_cfg(origin: &str) -> KisConfig {
    KisConfig::new(origin, kis_creds(), KisAccount::new("00000000", "01"))
}

fn ro_kis(cfg: KisConfig) -> Result<Broker<ReadOnly>, ConnectorError> {
    Broker::read_only(BrokerConfig::new().with_kis(cfg))
}

fn forbidden_host_err() -> ConnectorError {
    ConnectorError::InvalidConfig {
        reason: FORBIDDEN_HOST_REASON.to_owned(),
    }
}

fn unsupported(reason: &str) -> ConnectorError {
    ConnectorError::Unsupported {
        reason: reason.to_owned(),
    }
}

fn unknown(reason: &str) -> Observed<BalanceSnapshot> {
    Observed::Unknown {
        reason: reason.to_owned(),
    }
}

fn kis_scope(market: Market, mode: Mode) -> Scope {
    Scope {
        venue: Venue::Kis,
        account_ref: "acct-kis-kr-01".to_owned(),
        market,
        product: Product::Spot,
        mode,
        request_id: "req-kis-kr-01".to_owned(),
    }
}

fn kr_balance_reply(dnca: &str, nxdy: &str, prvs: Option<&str>) -> String {
    let tail = prvs
        .map(|d2| format!(r#","prvs_rcdl_excc_amt":"{d2}""#))
        .unwrap_or_default();
    format!(
        r#"{{"rt_cd":"0","msg_cd":"KIOK0510","msg1":"OK","output1":[],"output2":[{{"dnca_tot_amt":"{dnca}","nxdy_excc_amt":"{nxdy}"{tail}}}]}}"#
    )
}

fn kr_quote_reply(price: &str) -> String {
    format!(
        r#"{{"rt_cd":"0","msg_cd":"MCA00000","msg1":"OK","output":{{"stck_prpr":"{price}","stck_sdpr":"71000","stck_mxpr":"92300","stck_llam":"49700","temp_stop_yn":"N","iscd_stat_cls_code":"00"}}}}"#
    )
}

fn assert_kr_balance_raw_unknown(raw_bodies: &[&str], expected_reason: &str) -> TestResult {
    let (clock, _, rt, deadline) = harness()?;
    let server = KisKrLoopback::start(raw_bodies.iter().map(|s| (*s).to_owned()).collect())?;
    let broker = ro_kis(kis_cfg(&server.origin))?;
    let scope = kis_scope(Market::Kr, Mode::Paper);
    for _ in 0..raw_bodies.len() {
        let obs = rt.block_on(broker.balances(&scope, &clock, deadline))?;
        assert_eq!(obs, unknown(expected_reason));
    }
    assert_eq!(server.finish()?.len(), raw_bodies.len());
    Ok(())
}

#[test]
fn kis_kr_balance_and_kr_quote_005930_pass_together_on_readonly_broker() -> TestResult {
    let (clock, expected_ts, rt, deadline) = harness()?;
    let krw = Currency::new("KRW")?;
    let instrument = Instrument {
        asset_class: AssetClass::Equity,
        product: Product::Spot,
        market: Market::Kr,
        symbol: "005930".to_owned(),
        exchange: "KRX".to_owned(),
        currency: krw.clone(),
    };
    let server = KisKrLoopback::start(vec![
        kr_balance_reply("10000000", "9500000", Some("9280000")),
        kr_quote_reply("72000"),
    ])?;
    let broker = ro_kis(kis_cfg(&server.origin))?;
    let scope = kis_scope(Market::Kr, Mode::Paper);

    let Observed::Known(bal) = rt.block_on(broker.balances(&scope, &clock, deadline))? else {
        return Err("expected Known KIS KR balance".into());
    };
    assert_eq!(bal.provider, Venue::Kis);
    assert_eq!(bal.market, Market::Kr);
    assert_eq!(bal.product, Product::Spot);
    assert_eq!(bal.observed_at, expected_ts);
    assert_eq!(
        bal.available_semantics,
        AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed
    );
    let entry = bal.entries.first().ok_or("missing KRW entry")?;
    assert_eq!(entry.free, Money::parse("9280000", krw.clone())?);
    assert_eq!(entry.locked, Money::parse("720000", krw.clone())?);

    let Observed::Known(quote) =
        rt.block_on(broker.quote(&scope, &instrument, &clock, deadline))?
    else {
        return Err("expected Known KIS KR quote".into());
    };
    assert_eq!(quote.symbol, "005930");
    assert_eq!(quote.price, Price::parse("72000", krw)?);

    let captured = server.finish()?;
    assert_eq!(captured.len(), 2);
    for (idx, req) in captured.iter().enumerate() {
        assert_eq!(req.method, "GET");
        let (exp_target, exp_tr) = if idx % 2 == 0 {
            (EXPECTED_KR_BALANCE_TARGET, "VTTC8434R")
        } else {
            (EXPECTED_KR_QUOTE_TARGET, "FHKST01010100")
        };
        assert_eq!(req.target, exp_target);
        assert_eq!(req.tr_id.as_deref(), Some(exp_tr));
    }
    Ok(())
}

#[test]
fn kis_kr_balance_rejects_live_mode_crypto_and_expired_token_with_zero_http() -> TestResult {
    let (clock, _, rt, deadline) = harness()?;
    let server = KisKrLoopback::start(Vec::new())?;
    let broker = ro_kis(kis_cfg(&server.origin))?;

    let live_err =
        rt.block_on(broker.balances(&kis_scope(Market::Kr, Mode::Live), &clock, deadline));
    assert_eq!(live_err, Err(unsupported("kis_live_mode_forbidden")));
    let crypto_err =
        rt.block_on(broker.balances(&kis_scope(Market::Crypto, Mode::Paper), &clock, deadline));
    assert_eq!(crypto_err, Err(unsupported("unsupported_market")));

    let expired_ts = UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(1_795_319_999)?)?;
    let expired_broker = ro_kis(KisConfig::new(
        &server.origin,
        kis_creds().with_token_expires_at(expired_ts),
        KisAccount::new("00000000", "01"),
    ))?;
    let obs = rt.block_on(expired_broker.balances(
        &kis_scope(Market::Kr, Mode::Paper),
        &clock,
        deadline,
    ))?;
    assert_eq!(obs, unknown("kis_token_expired"));
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn kis_kr_balance_demo_mode_and_fail_closed_parsing() -> TestResult {
    let (clock, ts, rt, deadline) = harness()?;
    let krw = Currency::new("KRW")?;
    let server = KisKrLoopback::start(vec![
        kr_balance_reply("5000000", "6000000", None),
        r#"{"rt_cd":"0","msg_cd":"KIOK0510","output1":[],"output2":[]}"#.to_owned(),
        r#"{"rt_cd":"0","msg_cd":"KIOK0510","output1":[],"output2":[{"dnca_tot_amt":"100","nxdy_excc_amt":"100"},{"dnca_tot_amt":"100","nxdy_excc_amt":"100"}]}"#.to_owned(),
        kr_balance_reply("-100", "100", None),
        r#"{"rt_cd":"0","msg_cd":"KIOK0510","output1":[],"output2":[{"dnca_tot_amt":1000,"nxdy_excc_amt":"1000"}]}"#.to_owned(),
        kr_balance_reply("1000", "1000", Some("not-a-number")),
    ])?;
    let broker = ro_kis(kis_cfg(&server.origin))?;

    let Observed::Known(demo_snap) =
        rt.block_on(broker.balances(&kis_scope(Market::Kr, Mode::Demo), &clock, deadline))?
    else {
        return Err("expected Known demo snap".into());
    };
    let demo_entry = demo_snap.entries.first().ok_or("missing KRW entry")?;
    assert_eq!(demo_snap.observed_at, ts);
    assert_eq!(demo_entry.free, Money::parse("5000000", krw.clone())?);
    assert_eq!(demo_entry.locked, Money::parse("0", krw)?);

    let scope = kis_scope(Market::Kr, Mode::Paper);
    for reason in [
        "kis_kr_balance_missing_output2_row",
        "kis_kr_balance_duplicate_output2_row",
        "kis_negative_dnca_tot_amt",
        "kis_missing_or_non_string_dnca_tot_amt",
        "kis_invalid_decimal_prvs_rcdl_excc_amt",
    ] {
        let obs = rt.block_on(broker.balances(&scope, &clock, deadline))?;
        assert_eq!(obs, unknown(reason));
    }
    assert_eq!(server.finish()?.len(), 6);
    Ok(())
}

#[test]
fn kis_kr_balance_rejects_duplicate_rt_cd_and_output2_json_keys() -> TestResult {
    assert_kr_balance_raw_unknown(
        &[
            r#"{"rt_cd":"1","rt_cd":"0","msg_cd":"KIOK0510","msg1":"OK","output1":[],"output2":[{"dnca_tot_amt":"10000000","nxdy_excc_amt":"9500000","prvs_rcdl_excc_amt":"9280000"}]}"#,
            r#"{"rt_cd":"1","rt_\u0063d":"0","msg_cd":"KIOK0510","msg1":"OK","output1":[],"output2":[{"dnca_tot_amt":"10000000","nxdy_excc_amt":"9500000"}]}"#,
            r#"{"rt_cd":"0","msg_cd":"KIOK0510","msg1":"OK","output1":[],"output2":[{"dnca_tot_amt":"100","nxdy_excc_amt":"100"}],"output2":[{"dnca_tot_amt":"10000000","nxdy_excc_amt":"9500000"}]}"#,
            r#"{"rt_cd":"0","msg_cd":"KIOK0510","msg1":"OK","output1":[],"output2":[{"dnca_tot_amt":"100","dnca_tot_amt":"10000000","nxdy_excc_amt":"9500000"}]}"#,
            r#"{"rt_cd":"0","msg_cd":"KIOK0510","msg1":"OK","output1":[],"output2":[{"dnca_tot_amt":"10000000","nxdy_excc_amt":"100","nxdy_excc_amt":"9500000"}]}"#,
            r#"{"extra_ratio":1.25,"rt_cd":"1","rt_cd":"0","msg_cd":"KIOK0510","output1":[],"output2":[{"dnca_tot_amt":"10000000","nxdy_excc_amt":"9500000"}]}"#,
        ],
        "kis_kr_balance_duplicate_json_key",
    )
}

#[test]
fn kis_kr_balance_accepts_decimal_json_numbers_in_non_calculation_fields() -> TestResult {
    let (clock, _, rt, deadline) = harness()?;
    let krw = Currency::new("KRW")?;
    let ok_body = r#"{"rt_cd":"0","msg_cd":"KIOK0510","msg1":"OK","extra_ratio":1.25,"neg_rate":-0.05,"sci_val":1.5e-3,"output1":[],"output2":[{"dnca_tot_amt":"10000000","nxdy_excc_amt":"9500000","prvs_rcdl_excc_amt":"9280000","row_ratio":0.75}]}"#;
    let bad_cash = r#"{"rt_cd":"0","msg_cd":"KIOK0510","msg1":"OK","output1":[],"output2":[{"dnca_tot_amt":1000.5,"nxdy_excc_amt":"9500000"}]}"#;
    let server = KisKrLoopback::start(vec![ok_body.to_owned(), bad_cash.to_owned()])?;
    let broker = ro_kis(kis_cfg(&server.origin))?;
    let scope = kis_scope(Market::Kr, Mode::Paper);

    let Observed::Known(bal) = rt.block_on(broker.balances(&scope, &clock, deadline))? else {
        return Err("expected Known KIS KR balance with decimal extra fields".into());
    };
    let entry = bal.entries.first().ok_or("missing KRW entry")?;
    assert_eq!(entry.free, Money::parse("9280000", krw.clone())?);
    assert_eq!(entry.locked, Money::parse("720000", krw)?);
    let obs = rt.block_on(broker.balances(&scope, &clock, deadline))?;
    assert_eq!(obs, unknown("kis_missing_or_non_string_dnca_tot_amt"));
    assert_eq!(server.finish()?.len(), 2);
    Ok(())
}

#[test]
fn kis_kr_balance_enforces_pinned_external_host_allowlist_with_zero_http() -> TestResult {
    let default_vts = kis_cfg(KIS_VTS_ORIGIN);
    assert!(!default_vts.allow_approved_external_read_hosts);
    assert_eq!(ro_kis(default_vts).err(), Some(forbidden_host_err()));

    for mock_origin in [
        "https://kis.mock.invalid",
        "https://kr.kis.mock.invalid",
        "http://localhost:29443",
        "http://[::1]:29443",
    ] {
        assert!(ro_kis(kis_cfg(mock_origin)).is_ok());
    }

    let (clock, _, rt, deadline) = harness()?;
    for approved in [
        KIS_VTS_ORIGIN,
        "https://openapivts.koreainvestment.com:29443/",
    ] {
        let broker = ro_kis(kis_cfg(approved).with_approved_external_read_hosts(true))?;
        let live_err =
            rt.block_on(broker.balances(&kis_scope(Market::Kr, Mode::Live), &clock, deadline));
        assert_eq!(live_err, Err(unsupported("kis_live_mode_forbidden")));
    }

    for bad in [
        "https://evil.example.com",
        "https://openapi.koreainvestment.com:9443",
        "http://openapivts.koreainvestment.com:29443",
        "https://openapivts.koreainvestment.com",
        "https://openapivts.koreainvestment.com:443",
        "https://sub.openapivts.koreainvestment.com:29443",
        "https://openapivts.koreainvestment.com.:29443",
    ] {
        let cfg = kis_cfg(bad).with_approved_external_read_hosts(true);
        assert_eq!(
            ro_kis(cfg).err(),
            Some(forbidden_host_err()),
            "must reject {bad}"
        );
    }
    assert_eq!(
        KisOrderClient::new(kis_cfg(KIS_VTS_ORIGIN).with_approved_external_read_hosts(true)).err(),
        Some(forbidden_host_err())
    );
    Ok(())
}
