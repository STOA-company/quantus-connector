//! Unit edge cases: Solidity integer bounds, signature malleability, state tokens, and cookies.
use qb_http_client::header::{HeaderMap, HeaderValue, SET_COOKIE};
use qb_types::{time::UtcInstant, Currency, Observed, Price, Qty, Secret};
use serde_json::{json, Value};

use crate::{
    adapters::grvt::{
        connect_state::{issue_state_token, verify_state_token, ConnectStateClaims},
        connect_types::GrvtConnectError,
        eip712_int::{encode_int, encode_uint},
        env::GrvtEnv,
        errors::GrvtOrderStatus,
        http_json::{extract_session, extract_session_at, ACCOUNT_ID_HEADER},
        k256_signer::{GrvtK256Eip712Signer, InMemoryGrvtSignerKeyStore},
        read::GrvtOrderStatusSnapshot,
        read_orders_parse::ParsedGrvtFill,
        reconcile_eval::evaluate_grvt_reconcile,
        signing::{GrvtEip712SignerPort, GrvtSignError, GrvtSignatureVrs},
        signing_typed::grvt_wallet_login_typed_data,
    },
    order::{IntentKey, LedgerRecord, LedgerState, OrderSide, PayloadFingerprint},
    reconcile::RecordedFill,
};

type UnitResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const U256_MAX: &str =
    "115792089237316195423570985008687907853269984665640564039457584007913129639935";
const U256_OVER: &str =
    "115792089237316195423570985008687907853269984665640564039457584007913129639936";
const I256_MAX: &str =
    "57896044618658097711785492504343953926634992332820282019728792003956564819967";
const I256_MIN_ABS: &str =
    "57896044618658097711785492504343953926634992332820282019728792003956564819968";
const I256_UNDER_ABS: &str =
    "57896044618658097711785492504343953926634992332820282019728792003956564819969";
const CURVE_ORDER: &str = "fffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141";
const ADDR: &str = "0x3333333333333333333333333333333333333333";

fn hex_or_error(got: Result<[u8; 32], GrvtSignError>) -> Result<String, String> {
    match got {
        Ok(word) => Ok(hex::encode(word)),
        Err(GrvtSignError::InvalidTypedData(reason)) => Err(reason.to_owned()),
        Err(other) => Err(other.to_string()),
    }
}

#[test]
fn uint_encoding_is_exact_at_the_width_limits() -> UnitResult {
    let fraction: Value = serde_json::from_str("1.0")?;
    let zeros = |tail: &str| Ok(format!("{tail:0>64}"));
    let over = || Err("uint_overflow".to_owned());
    for (bits, value, want) in [
        (256, json!(U256_MAX), Ok("f".repeat(64))),
        (256, json!(U256_OVER), over()),
        (
            256,
            json!(format!("0x{}", "f".repeat(64))),
            Ok("f".repeat(64)),
        ),
        (
            256,
            json!(format!("0x1{}", "0".repeat(64))),
            Err("invalid_uint_hex".to_owned()),
        ),
        (256, json!(u64::MAX), zeros("ffffffffffffffff")),
        (8, json!(255), zeros("ff")),
        (8, json!(256), over()),
        (8, json!("0x0ff"), zeros("ff")),
        (32, json!(4_294_967_295_u64), zeros("ffffffff")),
        (32, json!(4_294_967_296_u64), over()),
        (32, json!(-1), Err("invalid_uint_value".to_owned())),
        (32, fraction, Err("invalid_uint_value".to_owned())),
        (32, json!("-1"), Err("invalid_integer_string".to_owned())),
        (32, json!("+1"), Err("invalid_integer_string".to_owned())),
        (32, json!(" 1"), Err("invalid_integer_string".to_owned())),
        (32, json!(""), Err("invalid_integer_string".to_owned())),
        (32, json!("0x"), Err("invalid_uint_hex".to_owned())),
        (32, Value::Null, Err("invalid_uint_value".to_owned())),
        (264, json!(1), Err("unsupported_type".to_owned())),
    ] {
        assert_eq!(
            hex_or_error(encode_uint(bits, &value)),
            want,
            "uint{bits} {value}"
        );
    }
    Ok(())
}

#[test]
fn int_encoding_uses_twos_complement_and_rejects_each_overflow() -> UnitResult {
    let fraction: Value = serde_json::from_str("1.5")?;
    let ones = |tail: &str| Ok(format!("{tail:f>64}"));
    let zeros = |tail: &str| Ok(format!("{tail:0>64}"));
    let over = || Err("int_overflow".to_owned());
    for (bits, value, want) in [
        (256, json!(I256_MAX), Ok(format!("7{}", "f".repeat(63)))),
        (256, json!(I256_MIN_ABS), over()),
        (
            256,
            json!(format!("-{I256_MIN_ABS}")),
            Ok(format!("8{}", "0".repeat(63))),
        ),
        (256, json!(format!("-{I256_UNDER_ABS}")), over()),
        (256, json!(-1), Ok("f".repeat(64))),
        (256, json!("-1"), Ok("f".repeat(64))),
        (256, json!("-0"), zeros("")),
        (256, json!(i64::MIN), ones("8000000000000000")),
        (256, json!(u64::MAX), zeros("ffffffffffffffff")),
        (64, json!(i64::MIN), ones("8000000000000000")),
        (64, json!(u64::MAX), over()),
        (8, json!(127), zeros("7f")),
        (8, json!(128), over()),
        (8, json!(-128), ones("80")),
        (8, json!("-128"), ones("80")),
        (8, json!(-129), over()),
        (8, json!("-129"), over()),
        (8, json!("--1"), Err("invalid_integer_string".to_owned())),
        (8, json!("-"), Err("invalid_integer_string".to_owned())),
        (8, fraction, Err("invalid_int_value".to_owned())),
        (8, json!(true), Err("invalid_int_value".to_owned())),
    ] {
        assert_eq!(
            hex_or_error(encode_int(bits, &value)),
            want,
            "int{bits} {value}"
        );
    }
    Ok(())
}

/// `n - s`: the other valid-looking `s` for the same key and digest.
fn mirrored_s(s: &str) -> UnitResult<String> {
    let order = hex::decode(CURVE_ORDER)?;
    let low = hex::decode(s.trim_start_matches("0x"))?;
    let mut borrow = 0_i16;
    let mut out = Vec::with_capacity(32);
    for (n, v) in order.iter().zip(&low).rev() {
        let diff = i16::from(*n) - i16::from(*v) - borrow;
        borrow = i16::from(diff < 0);
        out.push(u8::try_from(diff.rem_euclid(256))?);
    }
    out.reverse();
    Ok(format!("0x{}", hex::encode(out)))
}

#[test]
fn only_the_low_s_signature_recovers_the_wallet() -> UnitResult {
    let key = Secret::new(format!("0x{}", "11".repeat(32)));
    let mut store = InMemoryGrvtSignerKeyStore::new();
    let owner = store.insert_hex_key("owner", &key)?;
    let signer = GrvtK256Eip712Signer::new(store);
    let now_ns = 1_763_769_600_000_000_000_i64;
    let typed = grvt_wallet_login_typed_data(
        &owner,
        GrvtEnv::Testnet.chain_id(),
        7,
        now_ns + 60_000_000_000,
        i128::from(now_ns),
    )?;
    let signed = signer.sign_order_typed_data(&typed, "owner")?;
    let half_order = "7fffffffffffffffffffffffffffffff5d576e7357a4501ddfe92f46681b20a0";
    assert!(signed.s.trim_start_matches("0x") <= half_order);
    let low = GrvtSignatureVrs {
        r: signed.r.clone(),
        s: signed.s.clone(),
        v: signed.v,
    };
    assert_eq!(signer.recover_wallet_signer(&typed, &low)?, owner);

    let zero = format!("0x{}", "0".repeat(64));
    let order = format!("0x{CURVE_ORDER}");
    for (r, s) in [
        (signed.r.clone(), mirrored_s(&signed.s)?),
        (signed.r.clone(), zero.clone()),
        (zero, signed.s.clone()),
        (signed.r.clone(), order.clone()),
        (order, signed.s.clone()),
    ] {
        for v in [27, 28] {
            let forged = GrvtSignatureVrs {
                r: r.clone(),
                s: s.clone(),
                v,
            };
            assert_eq!(
                signer.recover_wallet_signer(&typed, &forged),
                Err(GrvtSignError::InvalidSignatureFormat)
            );
        }
    }
    Ok(())
}

#[test]
fn state_token_expires_and_rejects_future_or_altered_tokens() -> UnitResult {
    let (key, issued, ttl) = (b"state-key-for-tests".as_slice(), 1_000_i64, 600_i64);
    let claims = ConnectStateClaims {
        uid: "u".to_owned(),
        wallet: ADDR.to_owned(),
        network: "testnet".to_owned(),
        main: ADDR.to_owned(),
        signer: ADDR.to_owned(),
        builder: ADDR.to_owned(),
        exp_ns: 1,
        nonce: 1,
        iat: issued,
    };
    let token = issue_state_token(key, &claims)?;
    let check = |token: &str, now| verify_state_token(key, token, now, ttl).map(|c| c.uid);
    assert_eq!(check(&token, issued), Ok("u".to_owned()));
    assert_eq!(check(&token, issued + ttl), Ok("u".to_owned()));
    assert_eq!(
        check(&token, issued + ttl + 1),
        Err(GrvtConnectError::StateExpired)
    );
    for now in [issued - 1, i64::MIN] {
        assert_eq!(check(&token, now), Err(GrvtConnectError::StateInvalid));
    }
    let altered = format!("A{}", token.get(1..).unwrap_or_default());
    for bad in [altered.as_str(), "", ".", "a.b", &format!("{token}.x")] {
        assert_eq!(check(bad, issued), Err(GrvtConnectError::StateInvalid));
    }
    assert!(verify_state_token(b"another-key", &token, issued, ttl).is_err());
    Ok(())
}

fn login_headers(cookies: &[&str]) -> UnitResult<HeaderMap> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCOUNT_ID_HEADER, HeaderValue::from_static(ADDR));
    for cookie in cookies {
        headers.append(SET_COOKIE, HeaderValue::from_str(cookie)?);
    }
    Ok(headers)
}

/// Reads the login cookie as of 2025-11-22T00:00:00Z.
fn session_cookie(cookies: &[&str]) -> UnitResult<Option<String>> {
    let now = UtcInstant::from_unix_timestamp(1_763_769_600)?;
    Ok(extract_session_at(&login_headers(cookies)?, now)
        .ok()
        .map(|session| session.cookie.expose().clone()))
}

#[test]
fn login_refuses_a_cookie_that_has_already_expired() -> UnitResult {
    for (expires, live) in [
        ("Wed, 01 Jan 2020 00:00:00 GMT", false),
        ("Fri, 21 Nov 2025 23:59:59 GMT", false),
        ("Sat, 22 Nov 2025 00:00:00 GMT", false),
        ("Sat, 22 Nov 2025 00:00:01 GMT", true),
        ("Mon, 01 Dec 2025 00:00:00 GMT", true),
        ("Thu, 01 Jan 2026 00:00:00 GMT", true),
        // Older spellings: dashes, two-digit years, asctime.
        ("Wed, 01-Jan-2020 00:00:00 GMT", false),
        ("Thursday, 01-Jan-70 00:00:00 GMT", false),
        ("Friday, 01-Jan-27 00:00:00 GMT", true),
        ("Fri Jan  1 00:00:00 2027", true),
        // An unreadable date is no proof that the cookie is live.
        ("0", false),
        ("", false),
        ("Fri, 01 Jan 2027", false),
        ("Fri, 32 Jan 2027 00:00:00 GMT", false),
        // Days the calendar does not have, next to the last day it does have.
        ("Fri, 31 Feb 2028 00:00:00 GMT", false),
        ("Wed, 30 Feb 2028 00:00:00 GMT", false),
        ("Tue, 29 Feb 2028 00:00:00 GMT", true),
        ("Mon, 29 Feb 2027 00:00:00 GMT", false),
        ("Sun, 28 Feb 2027 00:00:00 GMT", true),
        ("Mon, 29 Feb 2100 00:00:00 GMT", false),
        ("Tue, 29 Feb 2400 00:00:00 GMT", true),
        ("Sun, 31 Apr 2028 00:00:00 GMT", false),
        ("Sun, 30 Apr 2028 00:00:00 GMT", true),
        ("Sat, 31 Jun 2028 00:00:00 GMT", false),
        ("Sun, 31 Sep 2028 00:00:00 GMT", false),
        ("Fri, 31 Nov 2028 00:00:00 GMT", false),
        ("Sun, 31 Dec 2028 00:00:00 GMT", true),
        ("Sat, 00 Jan 2028 00:00:00 GMT", false),
        // The last readable second of a day is 23:59:59; a leap second is refused.
        ("Fri, 01 Jan 2027 23:59:59 GMT", true),
        ("Fri, 01 Jan 2027 23:59:60 GMT", false),
        ("Fri, 01 Jan 2027 23:60:00 GMT", false),
        ("Fri, 01 Foo 2027 00:00:00 GMT", false),
        ("Fri, 01 Jan 2027 24:00:00 GMT", false),
        ("Fri, 01 Jan 2027 00:00:00 +0900", false),
    ] {
        let cookie = format!("gravity=abc; Path=/; Expires={expires}; HttpOnly");
        let want = live.then_some("gravity=abc");
        assert_eq!(session_cookie(&[&cookie])?.as_deref(), want, "{expires:?}");
    }
    // The production entry point applies the same check with the system clock.
    let accepted = |cookie| login_headers(&[cookie]).map(|h| extract_session(&h).is_ok());
    assert!(!accepted(
        "gravity=abc; Expires=Wed, 01 Jan 2020 00:00:00 GMT"
    )?);
    assert!(accepted(
        "gravity=abc; Expires=Fri, 31 Dec 9999 23:59:59 GMT"
    )?);
    Ok(())
}

#[test]
fn login_accepts_only_a_live_gravity_cookie() -> UnitResult {
    for (cookies, want) in [
        (vec!["gravity=abc; Path=/; HttpOnly"], Some("gravity=abc")),
        (vec!["gravity=abc; Max-Age=3600"], Some("gravity=abc")),
        (
            vec!["gravity=abc; Expires=Fri, 01 Jan 2027 00:00:00 GMT"],
            Some("gravity=abc"),
        ),
        (vec!["other=1", "gravity=abc"], Some("gravity=abc")),
        (
            vec!["gravity=old; Max-Age=0", "gravity=new"],
            Some("gravity=new"),
        ),
        // Another cookie whose name or value merely contains the text.
        (vec!["antigravity=abc"], None),
        (vec!["other=gravity=abc"], None),
        // Deletion instructions are not a session.
        (vec!["gravity=abc; Max-Age=0"], None),
        (vec!["gravity=abc; max-age=-1; Path=/"], None),
        (
            vec!["gravity=abc; Expires=Thu, 01 Jan 1970 00:00:00 GMT"],
            None,
        ),
        (
            vec!["gravity=abc; expires=Thu, 01-Jan-1970 00:00:00 GMT"],
            None,
        ),
        (vec!["gravity="], None),
        (vec!["gravity=\"\"; Path=/"], None),
        (vec!["gravity"], None),
        (vec![], None),
    ] {
        assert_eq!(session_cookie(&cookies)?.as_deref(), want, "{cookies:?}");
    }
    Ok(())
}

#[test]
fn reconcile_refuses_a_fill_priced_in_another_currency() -> UnitResult {
    let at = UtcInstant::from_offset(time::OffsetDateTime::from_unix_timestamp(1_763_769_600)?)?;
    let one = Qty::parse("1")?;
    let order = GrvtOrderStatusSnapshot {
        order_id: Some("o1".to_owned()),
        client_order_id: Some("77".to_owned()),
        instrument: "BTC_USDT_Perp".to_owned(),
        side: OrderSide::Buy,
        is_market: false,
        status: GrvtOrderStatus::Filled,
        reject_reason: None,
        size: one.clone(),
        traded_size: one.clone(),
        remaining_qty: Qty::parse("0")?,
        limit_price: None,
        avg_fill_price: None,
        observed_at: at,
    };
    let fill = ParsedGrvtFill {
        instrument: "BTC_USDT_Perp".to_owned(),
        order_id: "o1".to_owned(),
        client_order_id: None,
        fill: RecordedFill {
            execution_id: "f1".to_owned(),
            qty: one.clone(),
            price: Price::parse("70000", Currency::new("USDT")?)?,
            sequence: 1,
            occurred_at_unix_secs: 1,
        },
    };
    for (currency, want) in [
        ("USDT", None),
        ("USDC", Some("grvt_reconcile_fill_currency_mismatch")),
    ] {
        let record = LedgerRecord {
            intent_key: IntentKey {
                round_id: "r".to_owned(),
                account_id: "acct".to_owned(),
                strategy_run_id: "s".to_owned(),
                instrument_id: "BTC_USDT_Perp".to_owned(),
                side: OrderSide::Buy,
                leg_seq: 1,
            },
            fingerprint: PayloadFingerprint::parse_hex("a".repeat(64))
                .map_err(|err| err.to_string())?,
            client_order_id: "77".to_owned(),
            requested_qty: one.clone(),
            order_currency: Currency::new(currency)?,
            generation: 1,
            attempt_id: 1,
            state: LedgerState::Sending,
            reconciled: None,
        };
        let fills = std::slice::from_ref(&fill);
        let seen = evaluate_grvt_reconcile("acct", &record, &order, "o1", fills, 1, at);
        let got = match seen {
            Observed::Known(_) => None,
            Observed::Unknown { reason } => Some(reason),
        };
        assert_eq!(got.as_deref(), want);
    }
    Ok(())
}
