//! GRVT edge cases: expired sessions, fill paging, sides, currency, and settlement totals.
use qb_types::{Observed, Qty};
use quantus_connector::{
    grvt_build_terminal_authorize_payload, grvt_verify_terminal_authorize_payload,
    summarize_grvt_daily_settlement, GrvtBuilderAuthorizeRequest, GrvtBuilderMarketKind,
    GrvtBuilderTerminalOptIn, GrvtEnv, GrvtFillFeeRecord, GrvtOrderLookup, GrvtReconcileTarget,
    OrderSide, ReconcileStatus,
};
use rust_decimal::Decimal;
use serde_json::{json, Value};

use crate::{
    reconcile_tests::{fill_row, order_json, seed_submitted_intent},
    server::{MockGrvtServer, ServerReply},
    support::{
        clock, deadline, demo_scope, read_broker, runtime, sample_intent, ReconcileLedger,
        TestResult,
    },
};

const T1: &str = "1763769600100000000";

fn page(rows: &[Value], cursor: &Value) -> String {
    json!({ "result": rows, "next": cursor }).to_string()
}

/// A stale cookie fails that call, and the next call logs in again instead of failing forever.
#[test]
fn expired_session_fails_closed_once_and_then_recovers() -> TestResult {
    let expired = || ServerReply::json(401, r#"{"code":1000,"message":"unauthenticated"}"#);
    let good = || ServerReply::json(200, order_json("oid-1", "77", "OPEN", "1.0", "0"));
    let server = MockGrvtServer::start(vec![
        ServerReply::login_ok(),
        good(),
        expired(),
        ServerReply::login_ok(),
        good(),
    ])?;
    let (rt, clk, broker) = (runtime()?, clock()?, read_broker(&server.origin, 3)?);
    let lookup = GrvtOrderLookup::by_order_id("BTC_USDT_Perp", "oid-1");
    for want_known in [true, false, true] {
        let seen =
            rt.block_on(broker.grvt_order_status(&demo_scope(), &lookup, &clk, deadline()?))?;
        assert_eq!(matches!(seen, Observed::Known(_)), want_known, "{seen:?}");
    }
    let seen = server.finish()?;
    let logins: Vec<bool> = seen.iter().map(|req| req.path.contains("login")).collect();
    assert_eq!(logins, [true, false, false, true, false]);
    assert!(seen
        .iter()
        .filter(|req| !req.path.contains("login"))
        .all(|req| req.header("cookie") == Some("gravity=synth-rec-cookie")));
    Ok(())
}

/// Server bodies, then `Ok((filled, cancelled))` or the refusal reason.
type Case = (
    Vec<String>,
    Result<(&'static str, &'static str), &'static str>,
);

/// Runs one reconcile per case against one submitted intent.
fn run_cases(cases: &[Case]) -> TestResult {
    let mut replies = vec![
        ServerReply::login_ok(),
        ServerReply::DropTcp,
        ServerReply::login_ok(),
    ];
    for (bodies, _) in cases {
        replies.extend(
            bodies
                .iter()
                .map(|body| ServerReply::json(200, body.clone())),
        );
    }
    let server = MockGrvtServer::start(replies)?;
    let (rt, clk, ledger) = (runtime()?, clock()?, ReconcileLedger::new());
    drop(seed_submitted_intent(&rt, &server.origin, &ledger)?);
    let broker = read_broker(&server.origin, 5)?;
    let target = GrvtReconcileTarget::new(sample_intent(), "BTC_USDT_Perp");
    for (bodies, want) in cases {
        let seen = rt.block_on(broker.grvt_reconcile_order(
            &demo_scope(),
            &target,
            &ledger,
            &clk,
            deadline()?,
        ))?;
        match (&seen, want) {
            (Observed::Known(snap), Ok((filled, cancelled))) => {
                assert_eq!(snap.status, ReconcileStatus::Closed);
                assert_eq!(snap.cumulative_filled, Qty::parse(filled)?);
                assert_eq!(snap.confirmed_cancelled, Qty::parse(cancelled)?);
            }
            (Observed::Unknown { reason }, Err(why)) => {
                assert_eq!(reason, why, "{bodies:?}");
                let saved = ledger.record(&sample_intent()).and_then(|r| r.reconciled);
                assert!(saved.is_none());
            }
            _ => return Err(format!("{seen:?} != {want:?}").into()),
        }
    }
    drop(server.finish()?);
    Ok(())
}

#[test]
fn reconcile_refuses_wrong_side_account_cursor_and_overfill_then_conserves() -> TestResult {
    let cid = quantus_connector::grvt_client_order_id(&sample_intent().client_order_id());
    let order = |status: &str, traded: &str| order_json("oid-1", &cid, status, "1.0", traded);
    let fill = |id: &str, size: &str| fill_row(id, "oid-1", &cid, size, "70000", T1);
    let end = Value::from("");
    let sold = order("CANCELLED", "0.4")
        .replace(r#""is_buying_asset":true"#, r#""is_buying_asset":false"#);
    assert!(sold.contains(r#""is_buying_asset":false"#));
    let mut foreign = fill("f1", "0.4");
    if let Some(row) = foreign.as_object_mut() {
        row.insert("sub_account_id".to_owned(), json!(999));
    }
    let both = [fill("f1", "0.15"), fill("f2", "0.25"), fill("f1", "0.15")];
    // `next: null` must not hide the cursor in `next_cursor`.
    let first_page =
        json!({ "result": [fill("f1", "0.15")], "next": null, "next_cursor": "c2" }).to_string();
    run_cases(&[
        (
            vec![sold, page(&[fill("f1", "0.4")], &end)],
            Err("grvt_reconcile_side_mismatch"),
        ),
        (
            vec![order("CANCELLED", "0.4"), page(&[foreign], &end)],
            Err("grvt_fill_sub_account_mismatch"),
        ),
        (
            vec![
                order("CANCELLED", "0.4"),
                page(&[fill("f1", "0.4")], &json!(2)),
            ],
            Err("grvt_fills_invalid_cursor"),
        ),
        (
            vec![order("OPEN", "1.0"), page(&[fill("f1", "1.0")], &end)],
            Err("grvt_reconcile_open_zero_remaining"),
        ),
        (
            vec![order("FILLED", "1.5")],
            Err("grvt_order_filled_exceeds_size"),
        ),
        (
            vec![order("FILLED", "0.4"), page(&both, &end)],
            Err("grvt_reconcile_filled_qty_mismatch"),
        ),
        (
            vec![order("CANCELLED", "0.4"), page(&both[..1], &end)],
            Err("grvt_reconcile_fills_mismatch_traded_size"),
        ),
        (
            vec![order("MYSTERY", "0.4")],
            Err("grvt_order_unrecognized_status"),
        ),
        (
            vec![
                order("CANCELLED", "0.4"),
                first_page,
                page(&[fill("f2", "0.25")], &end),
            ],
            Ok(("0.4", "0.6")),
        ),
    ])?;
    assert_eq!(sample_intent().side, OrderSide::Buy);
    Ok(())
}

fn fee_row(id: &str, instrument: &str, notional: &str, builder: &str) -> Value {
    json!({
        "trade_id": id, "instrument": instrument, "notional_usd": notional,
        "fee_paid_usd": "5", "builder_fee_usd": builder, "settled_date_utc": "2026-12-20"
    })
}

#[test]
fn settlement_totals_are_exact_and_do_not_depend_on_row_order() -> TestResult {
    use GrvtBuilderMarketKind::{Perp, Spot};
    let sum = |kind, rows: &[Value]| -> Result<(Decimal, usize), String> {
        let records: Result<Vec<_>, _> = rows
            .iter()
            .map(GrvtFillFeeRecord::from_json_value)
            .collect();
        records
            .and_then(|records| summarize_grvt_daily_settlement("2026-12-20", kind, &records))
            .map(|s| (s.total_builder_fee_usd, s.unique_trade_count))
            .map_err(|err| err.to_string())
    };
    let (a, b) = (
        fee_row("t1", "BTC_USDT_Perp", "1000", "0.1"),
        fee_row("t2", "BTC_USDT_Perp", "1000", "0.2"),
    );
    let exact = Ok((Decimal::new(3, 1), 2));
    assert_eq!(sum(Perp, &[a.clone(), b.clone(), a.clone()]), exact);
    assert_eq!(sum(Perp, &[b, a.clone()]), exact);

    let clash = fee_row("t1", "BTC_USDT_Perp", "1000", "0.9");
    for rows in [[a.clone(), clash.clone()], [clash, a.clone()]] {
        let err = sum(Perp, &rows).err().unwrap_or_default();
        assert!(
            err.contains("grvt_settlement_conflicting_duplicate"),
            "{err}"
        );
    }
    let err = sum(Spot, &[a]).err().unwrap_or_default();
    assert!(
        err.contains("grvt_settlement_market_kind_mismatch"),
        "{err}"
    );
    assert!(sum(Spot, &[fee_row("t1", "BTC_USDT", "1000", "0.1")]).is_ok());
    for (notional, builder) in [("0", "0"), ("-1", "0"), ("1", "-0.1"), ("1e3", "0")] {
        assert!(sum(Perp, &[fee_row("t1", "BTC_USDT_Perp", notional, builder)]).is_err());
    }
    let max = "79228162514264337593543950335";
    let huge = [
        fee_row("t1", "BTC_USDT_Perp", max, "0"),
        fee_row("t2", "BTC_USDT_Perp", max, "0"),
    ];
    let err = sum(Perp, &huge).err().unwrap_or_default();
    assert!(err.contains("grvt_settlement_overflow"), "{err}");
    Ok(())
}

#[test]
fn builder_fee_env_accepts_plain_digits_only() {
    let load = |fee: &str| {
        GrvtBuilderTerminalOptIn::from_env_lookup(GrvtBuilderMarketKind::Perp, |name| {
            Some(if name.ends_with("ACCOUNT_ID") {
                format!("0x{}", "22".repeat(20))
            } else {
                fee.to_owned()
            })
        })
        .map(|opt| opt.map(|o| o.fee_tenths_bp()))
    };
    assert_eq!(load("100").ok(), Some(Some(100)));
    for bad in ["+20", "-1", "2.0", "0", "101", "0x14", "4294967296"] {
        assert!(load(bad).is_err(), "{bad}");
    }
}

/// The signed expiry is a number, so only its canonical text may stand for it.
#[test]
fn authorize_payload_accepts_only_a_canonical_expiration() -> TestResult {
    let addr = |byte: &str| format!("0x{}", byte.repeat(20));
    let opt_in = GrvtBuilderTerminalOptIn::new(&addr("22"), GrvtBuilderMarketKind::Perp, 20)?;
    let (main, signer) = (addr("33"), addr("44"));
    let signature = format!("0x{}1b", "11".repeat(64));
    let request = GrvtBuilderAuthorizeRequest {
        env: GrvtEnv::Testnet,
        main_account_id: &main,
        signer: &signer,
        signature_hex: &signature,
        expiration_ns: 1_763_769_600,
        nonce: 1,
    };
    let payload = grvt_build_terminal_authorize_payload(&opt_in, &request)?;
    for (text, want) in [
        ("1763769600", true),
        ("+1763769600", false),
        ("01763769600", false),
        (" 1763769600", false),
        ("0", false),
        ("-1", false),
        ("9223372036854775808", false),
    ] {
        let mut edited = payload.clone();
        *edited
            .pointer_mut("/signature/expiration")
            .ok_or("missing expiration")? = json!(text);
        let seen = grvt_verify_terminal_authorize_payload(
            &edited,
            GrvtEnv::Testnet,
            GrvtBuilderMarketKind::Perp,
        );
        assert_eq!(seen.is_ok(), want, "{text:?}");
    }
    Ok(())
}
