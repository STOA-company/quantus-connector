//! KIS and Toss read-path regressions.
use quantus_connector::{
    Market, OrderSide, TossOrderSnapshot, TossOrderStatus, TossReconcileTarget, Venue,
};
use rust_decimal::Decimal;
use serde_json::{json, Value};

use crate::{
    configs::{
        assert_not_saved, deadline, instant, instrument, intent, kis, known, ledger, unknown, Kr,
        KIS_CANO, NOW_SECS,
    },
    env::Env,
    server::{Reply, TestResult},
};

#[test]
fn kis_duplicate_json_key_is_unknown_instead_of_last_value_wins() -> TestResult {
    let doubled_price = r#"{"rt_cd":"0","output":{"stck_prpr":"70000","stck_prpr":"1","temp_stop_yn":"N","iscd_stat_cls_code":"00"}}"#;
    let doubled_status = r#"{"rt_cd":"1","rt_cd":"0","output":{"stck_prpr":"70000"}}"#;
    let clean = r#"{"rt_cd":"0","output":{"stck_prpr":"70000","temp_stop_yn":"N","iscd_stat_cls_code":"00"}}"#;
    let env = Env::new(
        Kr::Kis,
        vec![
            Reply::raw(200, doubled_price),
            Reply::raw(200, doubled_status),
            Reply::raw(200, clean),
        ],
    )?;
    let inst = instrument(Market::Kr)?;
    let quote = || -> TestResult<_> {
        Ok(env
            .rt
            .block_on(env.broker.quote(&env.kr, &inst, &env.clock, deadline()?))?)
    };
    assert_eq!(unknown(quote()?)?, "kis_duplicate_json_key");
    assert_eq!(unknown(quote()?)?, "kis_duplicate_json_key");
    assert_eq!(known(quote()?)?.price.amount(), "70000");
    assert_eq!(env.finish()?.len(), 3);
    Ok(())
}

#[test]
fn kis_account_number_is_absent_from_debug_output() {
    let cfg = kis("http://127.0.0.1:1");
    let account = format!("{:?}", cfg.account);
    let whole = format!("{cfg:?}");
    assert!(!account.contains(KIS_CANO) && !whole.contains(KIS_CANO));
    assert!(account.contains("REDACTED"));
}

fn toss_order(id: &str, qty: &str, filled: &str, extra: &Value) -> Value {
    let mut row = json!({
        "orderId": id, "symbol": "005930", "quantity": qty,
        "execution": {"filledQuantity": filled}, "status": "PARTIAL_FILLED"
    });
    if let (Some(row), Some(extra)) = (row.as_object_mut(), extra.as_object()) {
        row.extend(extra.clone());
    }
    row
}

fn toss_orders(rows: &[Value]) -> Reply {
    Reply::json(&json!({"result": {"hasNext": false, "orders": rows}}))
}

#[test]
fn toss_open_orders_refuse_overfill_and_repeated_order_ids() -> TestResult {
    let none = json!({});
    let env = Env::new(
        Kr::Toss,
        vec![
            toss_orders(&[toss_order("o-1", "5", "9", &none)]),
            toss_orders(&[toss_order(
                "o-1",
                "5",
                "2",
                &json!({"remainingQuantity": "99"}),
            )]),
            toss_orders(&[
                toss_order("o-1", "5", "2", &none),
                toss_order("o-1", "5", "2", &none),
            ]),
            toss_orders(&[toss_order("o-1", "5", "2", &json!({"side": "HOLD"}))]),
            toss_orders(&[
                toss_order(
                    "o-1",
                    "5",
                    "2",
                    &json!({"side": "BUY", "remainingQuantity": "3"}),
                ),
                toss_order("o-2", "5", "2", &none),
            ]),
        ],
    )?;
    let open = || -> TestResult<_> {
        Ok(env.rt.block_on(
            env.broker
                .toss_open_orders(&env.kr, None, &env.clock, deadline()?),
        )?)
    };
    assert_eq!(unknown(open()?)?, "toss_open_orders_quantity_exceeded");
    assert_eq!(unknown(open()?)?, "toss_open_orders_quantity_exceeded");
    assert_eq!(unknown(open()?)?, "toss_open_orders_duplicate_order_id");
    assert_eq!(unknown(open()?)?, "toss_order_invalid_side");
    let order_ids: Vec<_> = known(open()?)?
        .into_iter()
        .map(|row| row.order_id)
        .collect();
    assert_eq!(order_ids, vec!["o-1", "o-2"]);
    env.finish()?;
    Ok(())
}

#[test]
fn toss_order_snapshot_public_fields_remain_backwards_compatible() -> TestResult {
    let snapshot = TossOrderSnapshot {
        provider: Venue::Toss,
        order_id: "o-compat".to_owned(),
        client_order_id: Some("cid-compat".to_owned()),
        symbol: "005930".to_owned(),
        market: Market::Kr,
        quantity: Some(Decimal::from(5)),
        order_amount: None,
        filled: Decimal::from(2),
        cancelled: None,
        remaining: Some(Decimal::from(3)),
        status: TossOrderStatus::Partial,
        observed_at: instant(NOW_SECS)?,
    };
    assert_eq!(snapshot.order_id, "o-compat");
    assert_eq!(snapshot.status, TossOrderStatus::Partial);
    Ok(())
}

#[test]
fn toss_reconcile_refuses_a_row_for_the_opposite_side() -> TestResult {
    let row = |side: &str| toss_orders(&[toss_order("o-7", "5", "2", &json!({"side": side}))]);
    let env = Env::new(Kr::Toss, vec![row("SELL"), row("HOLD"), row("BUY")])?;
    let book = ledger()?;
    let key = intent("005930", OrderSide::Buy, 1);
    book.seed_accepted(&key, "o-7", "5", "KRW", instant(NOW_SECS)?)?;
    let target = TossReconcileTarget::new(key.clone(), "005930").with_order_id("o-7");
    let run = || -> TestResult<_> {
        Ok(env.rt.block_on(env.broker.toss_reconcile_order(
            &env.kr,
            &target,
            &book,
            &env.clock,
            deadline()?,
        ))?)
    };
    assert_eq!(unknown(run()?)?, "toss_reconcile_side_mismatch");
    assert_not_saved(&book, &key)?;
    assert_eq!(unknown(run()?)?, "toss_order_invalid_side");
    assert_not_saved(&book, &key)?;
    assert_eq!(known(run()?)?.cumulative_filled.value(), "2");
    env.finish()?;
    Ok(())
}

#[test]
fn toss_us_balance_is_unknown_when_a_holding_row_cannot_be_read() -> TestResult {
    let holdings = |items: Value| {
        Reply::json(&json!({"result": {
            "marketValue": {"amount": {"krw": "0", "usd": null}}, "items": items
        }}))
    };
    let cash = || Reply::json(&json!({"result": {"currency": "USD", "cashBuyingPower": "100"}}));
    for items in [
        json!([{"symbol": "AAPL"}]),
        json!([{"symbol": "AAPL", "marketCountry": "us"}]),
        json!(["AAPL"]),
        json!([{"symbol": "AAPL", "marketCountry": "US"}]),
    ] {
        let env = Env::new(Kr::Toss, vec![holdings(items), cash()])?;
        let observed = env
            .rt
            .block_on(env.broker.balances(&env.us, &env.clock, deadline()?))?;
        assert_eq!(unknown(observed)?, "toss_holdings_null_market_value");
        env.finish()?;
    }
    let env = Env::new(
        Kr::Toss,
        vec![
            holdings(json!([{"symbol": "005930", "marketCountry": "KR"}])),
            cash(),
        ],
    )?;
    let observed = env
        .rt
        .block_on(env.broker.balances(&env.us, &env.clock, deadline()?))?;
    assert_eq!(known(observed)?.entries.len(), 1);
    env.finish()?;
    Ok(())
}

#[test]
fn toss_kr_quote_refuses_a_price_in_another_currency() -> TestResult {
    let price = |ccy: Value| {
        Reply::json(&json!({"result": [
            {"symbol": "005930", "currency": ccy, "lastPrice": "70000"}
        ]}))
    };
    let book = |ccy: Value| {
        Reply::json(&json!({"result": {
            "currency": ccy,
            "bids": [{"price": "69900", "volume": "1"}],
            "asks": [{"price": "70000", "volume": "1"}]
        }}))
    };
    let env = Env::new(
        Kr::Toss,
        vec![
            price(json!("USD")),
            book(Value::Null),
            price(json!("KRW")),
            book(json!("USD")),
            price(json!("KRW")),
            book(Value::Null),
        ],
    )?;
    let inst = instrument(Market::Kr)?;
    let quote = || -> TestResult<_> {
        Ok(env
            .rt
            .block_on(env.broker.quote(&env.kr, &inst, &env.clock, deadline()?))?)
    };
    assert_eq!(unknown(quote()?)?, "toss_kr_quote_currency_mismatch");
    assert_eq!(unknown(quote()?)?, "toss_kr_quote_currency_mismatch");
    assert_eq!(known(quote()?)?.price.amount(), "70000");
    env.finish()?;
    Ok(())
}
