//! KIS domestic holdings (`VTTC8434R` `output1`) on `Broker<ReadOnly>` — exact rows, zero
//! rows dropped, and every doubtful answer is `Unknown` (never a partial or guessed list).
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::Duration,
};

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Observed, Secret,
};
use quantus_connector::{
    Broker, BrokerConfig, ConnectorError, KisAccount, KisConfig, KisCredentials, Market, Mode,
    Product, Scope, Venue,
};
use time::OffsetDateTime;

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Loopback {
    origin: String,
    stop: Arc<AtomicBool>,
    handle: thread::JoinHandle<Result<Vec<String>, std::io::Error>>,
}

/// Serves `(extra header line, body)` per request, in order; records request targets.
fn serve(replies: Vec<(&'static str, String)>) -> Result<Loopback, std::io::Error> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let origin = format!("http://{}", listener.local_addr()?);
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let handle = thread::spawn(move || -> Result<Vec<String>, std::io::Error> {
        let mut seen = Vec::new();
        while !stop_bg.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
                    let mut reader = BufReader::new(&stream);
                    let mut first = String::new();
                    reader.read_line(&mut first)?;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    seen.push(
                        first
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or_default()
                            .to_owned(),
                    );
                    if let Some((extra, body)) = replies.get(seen.len() - 1) {
                        let resp = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                        drop(stream.write_all(resp.as_bytes()));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    let (_tx, rx) = mpsc::channel::<()>();
                    let _ = rx.recv_timeout(Duration::from_millis(5));
                }
                Err(e) => return Err(e),
            }
        }
        Ok(seen)
    });
    Ok(Loopback {
        origin,
        stop,
        handle,
    })
}

fn row(pdno: &str, held: &str, sellable: &str) -> String {
    format!(
        r#"{{"pdno":"{pdno}","prdt_name":"종목","hldg_qty":"{held}","ord_psbl_qty":"{sellable}","pchs_avg_pric":"70000.5000","prpr":"71000","evlu_amt":"710000"}}"#
    )
}

fn body(rows: &[String]) -> String {
    format!(
        r#"{{"rt_cd":"0","msg_cd":"KIOK0510","msg1":"OK","output1":[{}],"output2":[{{"dnca_tot_amt":"1","nxdy_excc_amt":"1"}}]}}"#,
        rows.join(",")
    )
}

fn scope(mode: Mode) -> Scope {
    Scope {
        venue: Venue::Kis,
        account_ref: "acct-kis-kr-holdings".to_owned(),
        market: Market::Kr,
        product: Product::Spot,
        mode,
        request_id: "req-holdings".to_owned(),
    }
}

fn broker(origin: &str) -> Result<Broker<quantus_connector::ReadOnly>, ConnectorError> {
    let creds = KisCredentials::new(
        Secret::new("synth-kis-kr-token".to_owned()),
        Secret::new("synth-kis-kr-appkey".to_owned()),
        Secret::new("synth-kis-kr-appsec".to_owned()),
    );
    let cfg = KisConfig::new(origin, creds, KisAccount::new("00000000", "01"));
    Broker::read_only(BrokerConfig::new().with_kis(cfg))
}

#[test]
fn kr_holdings_are_exact_and_doubt_is_unknown() -> TestResult {
    let ts = UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(1_795_320_000)?)?;
    let clock = FixedClock(ts);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let deadline = Deadline::after(Duration::from_secs(3)).ok_or("deadline")?;
    let good = body(&[row("005930", "10", "8"), row("000660", "0", "0")]);
    let replies = vec![
        ("", good.clone()),
        ("tr_cont: M\r\n", good),
        ("", body(&[row("005930", "1", "2")])),
        (
            "",
            body(&[row("005930", "1", "1"), row("005930", "2", "2")]),
        ),
        ("", body(&[row("005930", "-1", "0")])),
    ];
    let server = serve(replies)?;
    let broker = broker(&server.origin)?;
    let paper = scope(Mode::Paper);
    let Observed::Known(snap) =
        rt.block_on(broker.kis_kr_mock_holdings(&paper, &clock, deadline))?
    else {
        return Err("first read must be known".into());
    };
    assert_eq!(
        snap.positions.len(),
        1,
        "zero-quantity row is not a holding"
    );
    let first = snap.positions.first().ok_or("row")?;
    assert_eq!(
        (
            first.symbol.as_str(),
            first.quantity.value(),
            first.sellable.value()
        ),
        ("005930", "10".to_owned(), "8".to_owned())
    );
    assert_eq!(first.average_price.amount(), "70000.5");
    assert_eq!(snap.observed_at, ts);
    for expected in [
        "kis_kr_holdings_more_pages",
        "kis_kr_sellable_exceeds_held",
        "kis_kr_holdings_duplicate_symbol",
    ] {
        let got = rt.block_on(broker.kis_kr_mock_holdings(&paper, &clock, deadline))?;
        assert_eq!(
            got,
            Observed::Unknown {
                reason: expected.to_owned()
            }
        );
    }
    let negative = rt.block_on(broker.kis_kr_mock_holdings(&paper, &clock, deadline))?;
    assert!(
        matches!(negative, Observed::Unknown { .. }),
        "negative quantity is never a holding"
    );
    // Live mode never sends a request.
    let live = rt.block_on(broker.kis_kr_mock_holdings(&scope(Mode::Live), &clock, deadline));
    assert!(live.is_err());
    server.stop.store(true, Ordering::Release);
    let seen = server.handle.join().map_err(|_| "server panicked")??;
    assert_eq!(seen.len(), 5, "live mode made no request");
    assert!(seen
        .iter()
        .all(|t| t.starts_with("/uapi/domestic-stock/v1/trading/inquire-balance?")));
    Ok(())
}
