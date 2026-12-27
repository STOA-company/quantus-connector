//! Upbit, Bithumb, and Korbit error text and wire-number parsing.
use quantus_connector::{
    parse_iso_to_unix_ms, parse_wire_decimal, BithumbConfig, BithumbReadClient, KrwObserved,
    KrwVenue,
};
use serde_json::json;

use crate::{
    krw_read_tests::read_balances,
    krw_reconcile_tests::{creds, scope, VENUES},
    support::{clock, deadline, run, Mock, TestResult, Violations, API_KEY, API_SECRET},
};

/// A venue or gateway that echoes request headers must not put the key, secret, or JWT in errors.
#[test]
fn echoed_credentials_are_redacted_from_error_text() -> TestResult {
    // Synthetic token, split so secret scanners do not flag it.
    let jwt = concat!(
        "eyJhbGciOiJIUzI1NiJ9",
        ".",
        "eyJhY2Nlc3Nfa2V5IjoiU3ludGgzIn0",
        ".",
        "c2lnbmF0dXJl"
    );
    run(async {
        let mut bad = Violations::default();
        let echoes = [
            format!("Authorization: Bearer {jwt}"),
            format!("access_key={API_KEY}"),
            format!("secret \"{API_SECRET}\" rejected"),
            API_KEY.to_owned(),
        ];
        for venue in VENUES {
            for echo in &echoes {
                let envelope = json!({"success":false,
                    "error":{"name":echo,"message":echo,"code":400}});
                let replies = [
                    (400, envelope.to_string()),
                    (429, envelope.to_string()),
                    (429, format!("<html>{echo}</html>")),
                ];
                for reply in replies {
                    let status = reply.0;
                    let srv = Mock::start(vec![reply])?;
                    let out = read_balances(venue, &srv.origin).await?;
                    let KrwObserved::Unknown { error } = out else {
                        bad.check(format!("{venue:?} {status} trusted"), false);
                        continue;
                    };
                    let text = format!(
                        "{:?} {} {:?} {} {error:?}",
                        error.code, error.message, error.raw_body, error.reason
                    );
                    let leaked = [jwt, API_KEY, API_SECRET].iter().any(|s| text.contains(s));
                    bad.check(format!("{venue:?} {status} leak: {text}"), !leaked);
                }
            }
        }
        bad.finish()
    })
}

#[test]
fn readable_error_text_and_codes_survive_redaction() -> TestResult {
    run(async {
        let body = json!({"error":{"name":"MIN_ORDER_AMOUNT_5000_KRW",
            "message":"Minimum order is 5000 KRW, retry after 30 seconds"}});
        let srv = Mock::start(vec![(400, body.to_string())])?;
        let out = read_balances(KrwVenue::Bithumb, &srv.origin).await?;
        let KrwObserved::Unknown { error } = out else {
            return Err("expected unknown".into());
        };
        assert_eq!(error.code.as_deref(), Some("MIN_ORDER_AMOUNT_5000_KRW"));
        assert_eq!(
            error.message,
            "Minimum order is 5000 KRW, retry after 30 seconds"
        );
        Ok(())
    })
}

#[test]
fn nameless_error_envelope_on_http_200_is_an_error() -> TestResult {
    run(async {
        let srv = Mock::ok(vec![json!({"error":{"message":"maintenance"},"data":[]})])?;
        let sc = scope(KrwVenue::Bithumb);
        let out = BithumbReadClient::new(BithumbConfig::new(&srv.origin, creds()))?
            .fetch_open_orders(&sc, None, &clock()?, deadline()?)
            .await?;
        assert!(matches!(out, KrwObserved::Unknown { .. }), "{out:?}");
        Ok(())
    })
}

#[test]
fn wire_numbers_and_dates_are_exact_or_absent() {
    assert_eq!(
        parse_wire_decimal("9e-05")
            .map(|d| d.to_string())
            .as_deref(),
        Some("0.00009")
    );
    assert_eq!(
        parse_wire_decimal("1.5E3")
            .map(|d| d.normalize().to_string())
            .as_deref(),
        Some("1500")
    );
    for raw in [
        "1_000",
        "1_0e2",
        "+1",
        ".5",
        "5.",
        "1,000",
        "NaN",
        "Infinity",
        "0x10",
        "1e400",
        "1e-400",
        // 30 significant digits: scientific notation used to round these silently.
        "1.23456789012345678901234567891e1",
    ] {
        assert_eq!(parse_wire_decimal(raw), None, "{raw}");
    }
    assert_eq!(
        parse_iso_to_unix_ms("1970-01-02T00:00:00Z"),
        Some(86_400_000)
    );
    assert!(parse_iso_to_unix_ms("2028-02-29T00:00:00Z").is_some());
    for raw in [
        "2026-02-29T00:00:00Z",
        "2026-02-31T00:00:00Z",
        "2026-04-31T00:00:00Z",
    ] {
        assert_eq!(parse_iso_to_unix_ms(raw), None, "{raw}");
    }
}
