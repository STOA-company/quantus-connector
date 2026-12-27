//! Binance and Bybit account reads, signing window bounds, and error text.
use qb_types::{Currency, Money, Observed};
use quantus_connector::{
    binance_order_fingerprint, bybit_order_fingerprint, ApprovalRecord, AssetClass,
    BinanceNewOrderRequest, BinanceOrderClient, BinanceOrderDispatchOutcome,
    BinanceOrderSubmitOutcome, BinanceWriteGuard, BybitNewOrderRequest, BybitOrderClient,
    BybitOrderDispatchOutcome, BybitOrderSubmitOutcome, BybitWriteGuard, Instrument, Market,
    OrderSide, PayloadFingerprint, PolicySnapshot, Product, Scope, Venue,
};
use serde_json::{json, Value};

use crate::{
    global_reconcile_tests::{binance_config, broker, bybit_config, bybit_page, global_scope},
    support::{
        at, clock, deadline, dec, intent, run, with, Boxed, Ledger, Mock, TestResult, Violations,
        ACCOUNT, API_KEY, API_SECRET, NOW_SECS,
    },
};

fn bybit_wallet(coins: Value) -> Value {
    json!({"retCode":0,"retMsg":"OK","time":NOW_SECS * 1000,
        "result":{"list":[{"accountType":"UNIFIED","coin":coins}]}})
}

/// `(label, reply, trusted)`: only trusted replies may become a known balance.
fn check_balances(venue: Venue, product: Product, cases: Vec<(&str, Value, bool)>) -> TestResult {
    run(async {
        let mut bad = Violations::default();
        for (label, body, trusted) in cases {
            let srv = Mock::ok(vec![body])?;
            let out = broker(&srv.origin)?
                .balances(&global_scope(venue, product), &clock()?, deadline()?)
                .await?;
            bad.check(
                format!("{venue:?} {product:?} {label}: {out:?}"),
                matches!(out, Observed::Known(_)) == trusted,
            );
        }
        bad.finish()
    })
}

/// A repeated asset row would double (or hide) money, whichever row is zero.
#[test]
fn binance_balances_refuse_duplicates_null_and_negative_rows() -> TestResult {
    let spot = |free: &str| json!({"asset":"USDT","free":free,"locked":"0"});
    let account = |rows: Value| json!({ "balances": rows });
    let cases = vec![
        ("one", account(json!([spot("5")])), true),
        ("empty", account(json!([])), true),
        ("null", account(Value::Null), false),
        ("twice", account(json!([spot("5"), spot("5")])), false),
        ("zero twin", account(json!([spot("0"), spot("5")])), false),
        ("negative", account(json!([spot("-5")])), false),
    ];
    check_balances(Venue::Binance, Product::Spot, cases)?;
    let linear = |v: &str| json!({"asset":"USDT","balance":v,"availableBalance":v});
    let cases = vec![
        ("one", json!([linear("5")]), true),
        ("null", Value::Null, false),
        ("twice", json!([linear("5"), linear("5")]), false),
    ];
    check_balances(Venue::Binance, Product::Linear, cases)
}

#[test]
fn bybit_balances_refuse_duplicates_null_and_negative_rows() -> TestResult {
    let coin = |v: &str| json!({"coin":"USDT","walletBalance":v,"locked":"0"});
    let cases = vec![
        ("one", bybit_wallet(json!([coin("5")])), true),
        ("null", bybit_wallet(Value::Null), false),
        ("twice", bybit_wallet(json!([coin("5"), coin("5")])), false),
        (
            "zero twin",
            bybit_wallet(json!([coin("0"), coin("5")])),
            false,
        ),
        ("negative", bybit_wallet(json!([coin("-5")])), false),
    ];
    check_balances(Venue::Bybit, Product::Spot, cases)
}

#[test]
fn binance_positions_refuse_repeats_and_contradicting_side() -> TestResult {
    let row = |amt: &str, side: &str| json!({"symbol":"BTCUSDT","positionAmt":amt,"positionSide":side,"entryPrice":"90000"});
    let cases = [
        (
            "hedge pair",
            json!([row("1", "LONG"), row("-2", "SHORT")]),
            true,
        ),
        ("one-way short", json!([row("-1", "BOTH")]), true),
        (
            "repeated row",
            json!([row("1", "LONG"), row("1", "LONG")]),
            false,
        ),
        ("negative long", json!([row("-1", "LONG")]), false),
        ("positive short", json!([row("1", "SHORT")]), false),
        ("null", Value::Null, false),
    ];
    run(async {
        let mut bad = Violations::default();
        for (label, body, trusted) in cases {
            let srv = Mock::ok(vec![body])?;
            let sc = global_scope(Venue::Binance, Product::Linear);
            let out = broker(&srv.origin)?
                .binance_positions(&sc, None, &clock()?, deadline()?)
                .await?;
            bad.check(
                format!("{label}: {out:?}"),
                matches!(out, Observed::Known(_)) == trusted,
            );
        }
        bad.finish()
    })
}

#[test]
fn bybit_positions_refuse_repeats_and_spot_category() -> TestResult {
    let account = json!({"retCode":0,"retMsg":"OK","time":1,
        "result":{"unifiedMarginStatus":5,"marginMode":"ISOLATED_MARGIN"}});
    let row = |side: &str| json!({"symbol":"BTCUSDT","side":side,"size":"1","avgPrice":"90000"});
    let cases = [
        (
            "hedge pair",
            "linear",
            json!([row("Buy"), row("Sell")]),
            true,
        ),
        (
            "repeated row",
            "linear",
            json!([row("Buy"), row("Buy")]),
            false,
        ),
        ("spot category", "spot", json!([row("Buy")]), false),
        ("null list", "linear", Value::Null, false),
    ];
    run(async {
        let mut bad = Violations::default();
        for (label, category, rows, trusted) in cases {
            let srv = Mock::ok(vec![account.clone(), bybit_page(category, rows)])?;
            let sc = global_scope(Venue::Bybit, Product::Linear);
            let out = broker(&srv.origin)?
                .bybit_positions(&sc, None, &clock()?, deadline()?)
                .await?;
            bad.check(
                format!("{label}: {out:?}"),
                matches!(out, Observed::Known(_)) == trusted,
            );
        }
        bad.finish()
    })
}

/// Spot and Linear share the native symbol `BTCUSDT`, so category and symbol must both match.
#[test]
fn bybit_quote_is_bound_to_category_and_symbol() -> TestResult {
    let row = json!({"symbol":"BTCUSDT","lastPrice":"90000"});
    let cases = [
        ("control", "linear", row.clone(), true),
        ("spot category", "spot", row.clone(), false),
        (
            "symbol missing",
            "linear",
            with(&row, "symbol", None),
            false,
        ),
        (
            "other symbol",
            "linear",
            with(&row, "symbol", Some(json!("ETHUSDT"))),
            false,
        ),
        (
            "negative price",
            "linear",
            with(&row, "lastPrice", Some(json!("-1"))),
            false,
        ),
    ];
    run(async {
        let mut bad = Violations::default();
        for (label, category, row, trusted) in cases {
            let srv = Mock::ok(vec![bybit_page(category, json!([row]))])?;
            let instrument = Instrument {
                asset_class: AssetClass::Crypto,
                product: Product::Linear,
                market: Market::Crypto,
                symbol: "BTC/USDT:USDT".to_owned(),
                exchange: "BYBIT".to_owned(),
                currency: Currency::new("USDT")?,
            };
            let sc = global_scope(Venue::Bybit, Product::Linear);
            let out = broker(&srv.origin)?
                .quote(&sc, &instrument, &clock()?, deadline()?)
                .await?;
            bad.check(
                format!("{label}: {out:?}"),
                matches!(out, Observed::Known(_)) == trusted,
            );
        }
        bad.finish()
    })
}

#[test]
fn signed_request_window_is_bounded_to_one_minute() -> TestResult {
    let origin = "http://127.0.0.1:9";
    for (window, allowed) in [(1, true), (60_000, true), (60_001, false), (0, false)] {
        let bybit =
            BybitOrderClient::new(bybit_config(origin).with_recv_window(window.to_string()));
        assert_eq!(bybit.is_ok(), allowed, "bybit {window}");
        let binance = BinanceOrderClient::new(binance_config(origin).with_recv_window_ms(window));
        assert_eq!(binance.is_ok(), allowed, "binance {window}");
    }
    Ok(())
}

fn write_evidence(
    scope: &Scope,
    fingerprint: PayloadFingerprint,
) -> Boxed<(PolicySnapshot, ApprovalRecord)> {
    let policy = PolicySnapshot {
        account_id: ACCOUNT.to_owned(),
        venue: scope.venue,
        market: scope.market,
        product: scope.product,
        mode: scope.mode,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        generation: 1,
        max_notional: Money::parse("100000", Currency::new("USDT")?)?,
        expires_at: at(NOW_SECS + 600)?,
    };
    let approval = ApprovalRecord {
        intent_key: intent("BTC/USDT", OrderSide::Buy, 1),
        fingerprint,
        generation: 1,
        approval_ref: "apr-test".to_owned(),
        approved_at: at(NOW_SECS)?,
    };
    Ok((policy, approval))
}

/// Bybit answers a bad signature with `origin_string[<timestamp><api key><window><params>]`.
#[test]
fn bybit_signature_error_never_surfaces_the_echoed_key() -> TestResult {
    run(async {
        let mut bad = Violations::default();
        let messages = [
            format!("error sign! origin_string[1788064000000{API_KEY}5000category=spot]"),
            format!("API key {API_KEY} is invalid."),
            format!("bad signature for secret={API_SECRET}"),
        ];
        for message in messages {
            let srv = Mock::ok(vec![json!({"retCode":10004,"retMsg":message,"result":{}})])?;
            let sc = global_scope(Venue::Bybit, Product::Spot);
            let request =
                BybitNewOrderRequest::limit("BTC/USDT", OrderSide::Buy, dec("0.1")?, dec("90000")?);
            let (policy, approval) = write_evidence(&sc, bybit_order_fingerprint(&sc, &request)?)?;
            let guard = BybitWriteGuard {
                policy: &policy,
                approval: &approval,
                intent_key: &approval.intent_key,
                scope: &sc,
            };
            let ledger = Ledger::default();
            let out = BybitOrderClient::new(bybit_config(&srv.origin))?
                .submit_order(&guard, &request, &ledger, &clock()?, deadline()?)
                .await?;
            bad.check(
                format!("not rejected: {out:?}"),
                matches!(
                    &out,
                    BybitOrderSubmitOutcome::Dispatched {
                        outcome: BybitOrderDispatchOutcome::Rejected {
                            ret_code: 10004,
                            ..
                        },
                        ..
                    }
                ),
            );
            let text = format!("{out:?} {:?}", ledger.get(&approval.intent_key));
            bad.check(
                format!("leak: {text}"),
                !text.contains(API_KEY) && !text.contains(API_SECRET),
            );
        }
        bad.finish()
    })
}

/// `-2010` covers both "insufficient balance" and "duplicate order"; only the message tells them
/// apart, so without one the order may already be live and must stay unknown.
#[test]
fn binance_2010_without_message_is_never_a_definite_rejection() -> TestResult {
    run(async {
        let mut bad = Violations::default();
        let cases = [
            (
                json!({"code":-2010,"msg":"Account has insufficient balance"}),
                true,
            ),
            (json!({"code":-2010,"msg":"Duplicate order sent."}), false),
            (json!({"code":-2010,"msg":""}), false),
            (json!({"code":-2010}), false),
        ];
        for (body, rejected) in cases {
            let srv = Mock::start(vec![(400, body.to_string())])?;
            let sc = global_scope(Venue::Binance, Product::Spot);
            let request = BinanceNewOrderRequest::spot_limit(
                "BTC/USDT",
                OrderSide::Buy,
                dec("0.1")?,
                dec("90000")?,
            );
            let (policy, approval) =
                write_evidence(&sc, binance_order_fingerprint(&sc, &request)?)?;
            let guard = BinanceWriteGuard {
                policy: &policy,
                approval: &approval,
                intent_key: &approval.intent_key,
                scope: &sc,
            };
            let out = BinanceOrderClient::new(binance_config(&srv.origin))?
                .submit_order(&guard, &request, &Ledger::default(), &clock()?, deadline()?)
                .await?;
            let is_rejected = matches!(
                &out,
                BinanceOrderSubmitOutcome::Dispatched {
                    outcome: BinanceOrderDispatchOutcome::Rejected { .. },
                    ..
                }
            );
            bad.check(format!("{body}: {out:?}"), is_rejected == rejected);
        }
        bad.finish()
    })
}
