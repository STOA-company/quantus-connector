//! Bitget edge cases: malformed UTA balances and positions, fees, and reconcile conservation.
use qb_types::{time::Clock, Observed, Price, Qty};
use quantus_connector::{
    bitget_evaluate_reconcile, BitgetAccountMode, BitgetExchangeOrderState, BitgetMyTradesQuery,
    BitgetOrderLookup, BitgetOrderStatusSnapshot, BitgetOrderUnit, BitgetPositionSide,
    BitgetReconcileInput, BitgetTradeFill, Broker, BrokerConfig, LedgerRecord, Mode, OrderSide,
    OrderType, Product, ReadOnly, ReconcileStatus,
};
use rust_decimal::Decimal;

use crate::{
    ledger::TestBitgetLedger,
    server::{
        json_ok, run_async, test_clock, test_config, test_deadline, test_intent, test_scope,
        MockBitgetServer, TestResult,
    },
};

type Boxed<T> = Result<T, Box<dyn std::error::Error>>;

fn uta(replies: &[String]) -> Boxed<(MockBitgetServer, Broker<ReadOnly>)> {
    let srv = MockBitgetServer::start(replies.iter().map(|body| json_ok(body)).collect())?;
    let cfg = test_config(&srv.origin).with_account_mode(BitgetAccountMode::UnifiedV3);
    let broker = Broker::read_only(BrokerConfig::new().with_bitget(cfg))?;
    Ok((srv, broker))
}

fn reason<T>(seen: Observed<T>) -> Option<String> {
    match seen {
        Observed::Known(_) => None,
        Observed::Unknown { reason } => Some(reason),
    }
}

#[test]
fn uta_balances_separate_an_empty_account_from_an_unreadable_one() -> TestResult {
    let missing = Some("bitget_uta_balance_missing_assets");
    let blank = Some("bitget_uta_balance_missing_available");
    let invalid = Some("bitget_balance_invalid_available");
    let cases = [
        (r#"{"assets":[]}"#, None),
        (r#"{"assets":null}"#, missing),
        ("{}", missing),
        ("[]", missing),
        ("null", missing),
        (r#"{"assets":[{"coin":"USDT","balance":"100"}]}"#, blank),
        (r#"{"assets":[{"coin":"USDT","available":null}]}"#, blank),
        (r#"{"assets":[{"coin":"USDT","available":" "}]}"#, blank),
        (r#"{"assets":[{"coin":"USDT","available":"-1"}]}"#, invalid),
        (r#"{"assets":[{"coin":"USDT","available":"1e3"}]}"#, invalid),
        (
            r#"{"assets":[{"coin":"USDT","available":"79228162514264337593543950336"}]}"#,
            invalid,
        ),
        (
            r#"{"assets":[{"coin":"USDT","available":"5"},{"coin":"USDT","available":"5"}]}"#,
            Some("bitget_balance_duplicate_asset"),
        ),
        (
            r#"{"assets":["USDT"]}"#,
            Some("bitget_balance_row_non_object"),
        ),
    ];
    run_async(async {
        let bodies: Vec<String> = cases.iter().map(|(body, _)| (*body).to_owned()).collect();
        let (_srv, broker) = uta(&bodies)?;
        let (clock, dl) = (test_clock()?, test_deadline()?);
        let scope = test_scope(Product::Linear, Mode::Demo);
        for (body, want) in cases {
            let seen = broker.balances(&scope, &clock, dl).await?;
            assert_eq!(reason(seen).as_deref(), want, "{body}");
        }
        Ok(())
    })
}

#[test]
fn uta_balances_reject_a_repeated_coin_in_any_row_order() -> TestResult {
    let repeated = Some("bitget_balance_duplicate_asset");
    let cases = [
        ([("USDT", "0"), ("USDT", "5")], repeated),
        ([("USDT", "5"), ("USDT", "0")], repeated),
        ([("USDT", "0"), ("USDT", "0")], repeated),
        ([("USDT", "0"), (" usdt ", "5")], repeated),
        ([("USDT", "0"), ("BTC", "5")], None),
        ([("USDT", "0"), ("BTC", "0")], None),
    ];
    let bodies = cases.map(|(rows, _)| {
        let rows = rows.map(|(coin, free)| format!(r#"{{"coin":"{coin}","available":"{free}"}}"#));
        format!(r#"{{"assets":[{}]}}"#, rows.join(","))
    });
    run_async(async {
        let (_srv, broker) = uta(&bodies)?;
        let (clock, dl) = (test_clock()?, test_deadline()?);
        let scope = test_scope(Product::Linear, Mode::Demo);
        for (rows, want) in cases {
            let seen = broker.balances(&scope, &clock, dl).await?;
            assert_eq!(reason(seen).as_deref(), want, "{rows:?}");
        }
        Ok(())
    })
}

#[test]
fn uta_positions_never_guess_a_direction_or_read_null_as_flat() -> TestResult {
    let missing = Err("bitget_uta_positions_missing_list");
    let bad_side = Err("bitget_position_invalid_side");
    let row = |side: &str, total: &str| {
        format!(r#"{{"list":[{{"symbol":"BTCUSDT",{side}"total":"{total}"}}]}}"#)
    };
    let cases = [
        (r#"{"list":[]}"#.to_owned(), Ok(None)),
        (r#"{"list":null}"#.to_owned(), missing),
        ("{}".to_owned(), missing),
        ("null".to_owned(), missing),
        (row("", "1"), bad_side),
        (row(r#""posSide":"net","#, "1"), bad_side),
        (row(r#""posSide":7,"#, "1"), bad_side),
        (row(r#""posSide":"long","#, "-1"), bad_side),
        (row("", "-1"), Ok(Some(BitgetPositionSide::Short))),
        (
            row(r#""posSide":"SHORT","#, "1"),
            Ok(Some(BitgetPositionSide::Short)),
        ),
        (
            row(r#""posSide":"long","#, "1"),
            Ok(Some(BitgetPositionSide::Long)),
        ),
        (row(r#""posSide":"net","#, "0"), Ok(None)),
        (
            row(r#""posSide":"long","#, "x"),
            Err("bitget_position_invalid_total"),
        ),
    ];
    run_async(async {
        let bodies: Vec<String> = cases.iter().map(|(body, _)| body.clone()).collect();
        let (_srv, broker) = uta(&bodies)?;
        let (clock, dl) = (test_clock()?, test_deadline()?);
        let scope = test_scope(Product::Linear, Mode::Demo);
        for (body, want) in cases {
            let seen = broker.bitget_positions(&scope, None, &clock, dl).await?;
            let got = match seen {
                Observed::Known(list) => Ok(list.first().map(|pos| pos.side)),
                Observed::Unknown { reason } => Err(reason),
            };
            assert_eq!(got, want.map_err(str::to_owned), "{body}");
        }
        Ok(())
    })
}

#[test]
fn malformed_fee_and_overfilled_order_are_unknown() -> TestResult {
    let fill = |fee: &str| {
        format!(
            r#"{{"list":[{{"execId":"e1","orderId":"o1","symbol":"BTCUSDT","side":"buy","execPrice":"60000","execQty":"0.01","feeDetail":[{{"feeCoin":"USDT"{fee}}}],"createdTime":"1"}}]}}"#
        )
    };
    let order = r#"{"orderId":"o1","clientOid":"c1","category":"USDT-FUTURES","symbol":"BTCUSDT","side":"buy","orderType":"limit","qty":"1","price":"60000","cumExecQty":"1.1","orderStatus":"partially_filled","createdTime":"1"}"#;
    run_async(async {
        let (_srv, broker) = uta(&[
            fill(r#","fee":"abc""#),
            fill(r#","fee":"""#),
            fill(r#","fee":"-0.20""#),
            order.to_owned(),
        ])?;
        let (clock, dl) = (test_clock()?, test_deadline()?);
        let scope = test_scope(Product::Linear, Mode::Demo);
        let query = BitgetMyTradesQuery::new("BTC/USDT:USDT");
        for want in [None, Some(Decimal::ZERO), Some(Decimal::new(-2, 1))] {
            let seen = broker.bitget_my_trades(&scope, &query, &clock, dl).await?;
            let got = match seen {
                Observed::Known(fills) => fills.first().map(|fill| fill.fee),
                Observed::Unknown { reason } => {
                    assert_eq!(reason, "bitget_fill_invalid_fee");
                    None
                }
            };
            assert_eq!(got, want);
        }
        let lookup = BitgetOrderLookup::by_order_id("BTC/USDT:USDT", "o1");
        let seen = broker
            .bitget_order_status(&scope, &lookup, &clock, dl)
            .await?;
        assert_eq!(
            reason(seen).as_deref(),
            Some("bitget_order_filled_exceeds_size")
        );
        Ok(())
    })
}

fn order(state: BitgetExchangeOrderState, filled: &str) -> Boxed<BitgetOrderStatusSnapshot> {
    Ok(BitgetOrderStatusSnapshot {
        order_id: "o1".to_owned(),
        client_oid: Some("c1".to_owned()),
        symbol: "BTC/USDT".to_owned(),
        native_symbol: "BTCUSDT".to_owned(),
        side: OrderSide::Buy,
        order_type: OrderType::Limit,
        unit: BitgetOrderUnit::BaseCoin,
        state,
        requested_base_qty: Some(Qty::parse("1")?),
        requested_quote_amount: None,
        filled_base_qty: Qty::parse(filled)?,
        remaining_base_qty: None,
        quote_volume: None,
        price: None,
        avg_price: None,
        reduce_only: false,
        margin_mode: None,
        created_at_ms: 1,
        observed_at: test_clock()?.now()?,
    })
}

fn fill(id: &str, qty: &str) -> Boxed<BitgetTradeFill> {
    Ok(BitgetTradeFill {
        trade_id: id.to_owned(),
        order_id: "o1".to_owned(),
        symbol: "BTC/USDT".to_owned(),
        side: OrderSide::Buy,
        price: Price::parse("50000", qb_types::Currency::new("USDT")?)?,
        qty: Qty::parse(qty)?,
        fee: Decimal::ZERO,
        fee_asset: "USDT".to_owned(),
        timestamp_ms: 1_000,
    })
}

fn record() -> Boxed<LedgerRecord> {
    TestBitgetLedger::default().insert_accepted(
        test_intent("BTC/USDT", OrderSide::Buy, 1),
        "c1",
        "o1",
        "1",
        "USDT",
        test_clock()?.now()?,
    )
}

/// Returns `(filled, cancelled, open, status)` or the refusal reason.
fn evaluate(
    order: &BitgetOrderStatusSnapshot,
    fills: &[BitgetTradeFill],
) -> Boxed<Result<(String, String, String, ReconcileStatus), String>> {
    let record = record()?;
    let seen = bitget_evaluate_reconcile(&BitgetReconcileInput {
        account_id: &record.intent_key.account_id,
        product: Product::Spot,
        demo: false,
        record: &record,
        order,
        fills,
        pages_fetched: 1,
        last_observed_at: order.observed_at,
    });
    Ok(match seen {
        Observed::Known(snap) => Ok((
            snap.cumulative_filled.value(),
            snap.confirmed_cancelled.value(),
            snap.open_remaining.value(),
            snap.status,
        )),
        Observed::Unknown { reason } => Err(reason),
    })
}

#[test]
fn reconcile_conserves_quantity_across_partial_fill_and_cancel() -> TestResult {
    use BitgetExchangeOrderState::{Cancelled, Live, PartiallyFilled};
    use ReconcileStatus::{Closed, Open};
    let a = fill("t1", "0.25")?;
    let both = [fill("t2", "0.15")?, a.clone(), a];
    for (state, filled, fills, cancelled, open, status) in [
        (Cancelled, "0.4", &both[..], "0.6", "0", Closed),
        (Cancelled, "0", &[], "1", "0", Closed),
        (PartiallyFilled, "0.4", &both[..], "0", "0.6", Open),
        (Live, "0", &[], "0", "1", Open),
    ] {
        let want = (
            filled.to_owned(),
            cancelled.to_owned(),
            open.to_owned(),
            status,
        );
        assert_eq!(evaluate(&order(state, filled)?, fills)?, Ok(want));
    }
    Ok(())
}

#[test]
fn reconcile_refuses_missing_contradictory_and_non_positive_fills() -> TestResult {
    use BitgetExchangeOrderState::{Cancelled, Filled, Live, PartiallyFilled, Rejected};
    let both = [fill("t1", "0.25")?, fill("t2", "0.15")?];
    let zero = [fill("t0", "0")?];
    let negative = [fill("t1", "0.5")?, fill("t2", "-0.1")?];
    let clash = [fill("t1", "0.25")?, fill("t1", "0.15")?];
    let over = [fill("t1", "1.5")?];
    for (state, filled, fills, want) in [
        (Cancelled, "0.4", &both[..1], "fills_mismatch_cum_exec_qty"),
        (PartiallyFilled, "0", &[], "partial_state_zero_fills"),
        (Filled, "0.4", &both[..], "filled_state_qty_mismatch"),
        (Rejected, "0.4", &both[..], "rejected_order_has_fills"),
        (Live, "0", &zero[..], "non_positive_fill"),
        (PartiallyFilled, "0.4", &negative[..], "non_positive_fill"),
        (Cancelled, "0.4", &clash[..], "conflicting_duplicate_fill"),
        (Filled, "1.5", &over[..], "overfill"),
    ] {
        let got = evaluate(&order(state, filled)?, fills)?;
        assert_eq!(got, Err(format!("bitget_reconcile_{want}")), "{state:?}");
    }
    Ok(())
}

#[test]
fn spot_market_buy_is_refused_even_when_labelled_base_coin() -> TestResult {
    let mut mislabelled = order(BitgetExchangeOrderState::Filled, "1")?;
    mislabelled.order_type = OrderType::Market;
    let refused = Err("bitget_reconcile_quote_coin_unit_ambiguous".to_owned());
    assert_eq!(evaluate(&mislabelled, &[fill("t1", "1")?])?, refused);
    mislabelled.unit = BitgetOrderUnit::QuoteCoin;
    assert_eq!(evaluate(&mislabelled, &[fill("t1", "1")?])?, refused);
    Ok(())
}
