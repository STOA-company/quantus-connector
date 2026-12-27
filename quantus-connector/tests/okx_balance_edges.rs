//! OKX balance and builder-tag edge cases.
use std::{
    io::{Read, Write},
    net::TcpListener,
    thread::{self, JoinHandle},
    time::Duration,
};

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Observed, Secret,
};
use quantus_connector::*;
use time::OffsetDateTime;

type Res<T = ()> = Result<T, Box<dyn std::error::Error>>;

const NOW: i64 = 1_763_769_600;

/// Serves one request per reply. `{echo}` in a reply is replaced by the request body.
fn serve(replies: Vec<String>) -> Res<(String, JoinHandle<Vec<String>>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let origin = format!("http://{}", listener.local_addr()?);
    let handle = thread::spawn(move || {
        let mut seen = Vec::new();
        for reply in replies {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            drop(stream.set_read_timeout(Some(Duration::from_secs(3))));
            let request = read_request(&mut stream);
            let body = request.split_once("\r\n\r\n").map_or("", |(_, body)| body);
            let text = reply.replace("{echo}", body);
            let raw = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                text.len()
            );
            drop(stream.write_all(raw.as_bytes()));
            seen.push(request);
        }
        seen
    });
    Ok((origin, handle))
}

fn read_request(stream: &mut impl Read) -> String {
    let mut raw = Vec::new();
    let mut chunk = [0_u8; 1024];
    while let Ok(count) = stream.read(&mut chunk) {
        raw.extend_from_slice(chunk.get(..count).unwrap_or_default());
        let text = String::from_utf8_lossy(&raw).to_ascii_lowercase();
        let Some((head, body)) = text.split_once("\r\n\r\n") else {
            if count == 0 {
                break;
            }
            continue;
        };
        let want = head
            .lines()
            .find_map(|line| line.strip_prefix("content-length:"))
            .and_then(|len| len.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if count == 0 || body.len() >= want {
            break;
        }
    }
    String::from_utf8_lossy(&raw).into_owned()
}

fn ctx() -> Res<(tokio::runtime::Runtime, FixedClock, Deadline)> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let at = UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(NOW)?)?;
    let deadline = Deadline::after(Duration::from_secs(10)).ok_or("deadline")?;
    Ok((rt, FixedClock(at), deadline))
}

#[test]
fn okx_balances_treat_missing_accounts_and_repeated_rows_as_unknown() -> Res {
    let usdt = r#"{"ccy":"USDT","availBal":"5","frozenBal":"1"}"#;
    let zero = r#"{"ccy":"usdt","availBal":"0","frozenBal":"0"}"#;
    let body = |rows: &str| format!(r#"{{"code":"0","data":[{{"details":[{rows}]}}]}}"#);
    let cases = [
        (body(""), Ok(0)),
        (body(usdt), Ok(1)),
        (body(zero), Ok(0)),
        // A zero row still counts as a repeat, whichever row comes first.
        (
            body(&format!("{zero},{usdt}")),
            Err("okx_duplicate_ccy_row"),
        ),
        (
            body(&format!("{usdt},{zero}")),
            Err("okx_duplicate_ccy_row"),
        ),
        (
            r#"{"code":"0","data":[]}"#.to_owned(),
            Err("okx_balance_empty_data"),
        ),
        (
            r#"{"code":"0","data":null}"#.to_owned(),
            Err("okx_missing_data"),
        ),
        (
            body(&format!("{usdt},{usdt}")),
            Err("okx_duplicate_ccy_row"),
        ),
        (
            body(r#"{"ccy":"USDT","availBal":"5","availBal":"500"}"#),
            Err("invalid_okx_json"),
        ),
        (
            body(r#"{"ccy":"USDT","availBal":"-1"}"#),
            Err("okx_negative_avail_bal"),
        ),
    ];
    let (origin, server) = serve(cases.iter().map(|(body, _)| body.clone()).collect())?;
    let auth = OkxAuthProfile::OAuth(OkxOAuthCredentials::new(Secret::new("t".repeat(12))));
    let broker = Broker::read_only(BrokerConfig::new().with_okx(OkxConfig::new(&origin, auth)))?;
    let (rt, clock, deadline) = ctx()?;
    let scope = Scope {
        venue: Venue::Okx,
        account_ref: "acct-edges".to_owned(),
        market: Market::Crypto,
        product: Product::Spot,
        mode: Mode::Demo,
        request_id: "req-edges".to_owned(),
    };
    for (body, want) in cases {
        let got = match rt.block_on(broker.balances(&scope, &clock, deadline))? {
            Observed::Known(snap) => Ok(snap.entries.len()),
            Observed::Unknown { reason } => Err(reason),
        };
        assert_eq!(got, want.map_err(str::to_owned), "{body}");
    }
    drop(server.join().map_err(|_| "server panicked")?);
    Ok(())
}

#[test]
fn builder_tag_keeps_case_and_rejects_hidden_characters() -> Res {
    let load = |raw: &str| {
        load_okx_builder_tag(|_| Some(raw.to_owned()))
            .map(|tag| tag.map(|code| code.as_str().to_owned()))
    };
    let full = "AbCdEfGhIjKlMnOp";
    assert_eq!(full.len(), 16);
    for raw in [full.to_owned(), format!("{full}\r\n"), format!("\t{full} ")] {
        assert_eq!(load(&raw)?.as_deref(), Some(full), "{raw:?}");
    }
    for bad in [
        format!("{full}q"),
        format!("{full}\u{a0}"),
        "Ab\r\nCd".to_owned(),
        "Ab\0Cd".to_owned(),
        "Ab\u{7f}".to_owned(),
        "Ab\u{200b}Cd".to_owned(),
        "\u{ff21}bCd".to_owned(),
        "Ab-Cd".to_owned(),
        "\r\n".to_owned(),
    ] {
        assert!(load(&bad).is_err(), "{bad:?}");
    }
    Ok(())
}
