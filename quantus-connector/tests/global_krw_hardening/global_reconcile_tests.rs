//! Binance and Bybit reconcile: opposite-side, wrong-category, overspent, or resized orders.
use qb_types::{Observed, Secret};
use quantus_connector::{
    BinanceConfig, BinanceCredentials, BinanceReconcileTarget, Broker, BrokerConfig, BybitConfig,
    BybitCredentials, BybitReconcileTarget, LedgerRecord, Market, Mode, Product, ReadOnly,
    ReconcileSnapshot, Scope, Venue,
};
use serde_json::{json, Value};

use crate::support::{
    accepted_buy, clock, deadline, run, with, Boxed, Ledger, Mock, TestResult, Violations, ACCOUNT,
    API_KEY, API_SECRET, NOW_SECS,
};

pub fn global_scope(venue: Venue, product: Product) -> Scope {
    Scope {
        venue,
        account_ref: ACCOUNT.to_owned(),
        market: Market::Crypto,
        product,
        mode: Mode::Demo,
        request_id: "req-test".to_owned(),
    }
}

pub fn bybit_config(origin: &str) -> BybitConfig {
    BybitConfig::new(
        origin,
        BybitCredentials::new(
            Secret::new(API_KEY.to_owned()),
            Secret::new(API_SECRET.to_owned()),
        ),
    )
}

pub fn binance_config(origin: &str) -> BinanceConfig {
    BinanceConfig::new(BinanceCredentials::new(
        Secret::new(API_KEY.to_owned()),
        Secret::new(API_SECRET.to_owned()),
    ))
    .with_dry_run(false)
    .with_spot_base_url(origin)
    .with_linear_base_url(origin)
}

/// One read-only broker holding both venues on the same loopback origin.
pub fn broker(origin: &str) -> Boxed<Broker<ReadOnly>> {
    Ok(Broker::read_only(
        BrokerConfig::new()
            .with_binance(binance_config(origin))
            .with_bybit(bybit_config(origin)),
    )?)
}

pub fn bybit_page(category: &str, rows: Value) -> Value {
    json!({"retCode":0,"retMsg":"OK","time":NOW_SECS * 1000,
        "result":{"category":category,"list":rows,"nextPageCursor":""}})
}

fn symbol(product: Product) -> &'static str {
    if product == Product::Spot {
        "BTC/USDT"
    } else {
        "BTC/USDT:USDT"
    }
}

async fn binance(
    product: Product,
    order: Value,
    trades: Value,
    record: LedgerRecord,
) -> Boxed<(Observed<ReconcileSnapshot>, bool)> {
    let srv = Mock::ok(vec![order, trades])?;
    let key = record.intent_key.clone();
    let ledger = Ledger::seeded(record);
    let out = broker(&srv.origin)?
        .binance_reconcile_order(
            &global_scope(Venue::Binance, product),
            &BinanceReconcileTarget::new(key.clone(), symbol(product)),
            &ledger,
            &clock()?,
            deadline()?,
        )
        .await?;
    let saved = ledger.get(&key).is_some_and(|r| r.reconciled.is_some());
    Ok((out, saved))
}

fn binance_order() -> Value {
    json!({"symbol":"BTCUSDT","orderId":11,"clientOrderId":"cid-1","side":"BUY","type":"LIMIT",
        "status":"CANCELED","origQty":"1","executedQty":"0.4","price":"90000","updateTime":1})
}

fn binance_trade() -> Value {
    json!({"id":7,"orderId":11,"symbol":"BTCUSDT","price":"90000","qty":"0.4","side":"BUY",
        "time":NOW_SECS * 1000})
}

#[test]
fn binance_reconcile_refuses_opposite_side_and_overfill() -> TestResult {
    run(async {
        let mut bad = Violations::default();
        for product in [Product::Spot, Product::Linear] {
            let parent = || accepted_buy(symbol(product), "USDT", "1", "11");
            let (good, saved) = binance(
                product,
                binance_order(),
                json!([binance_trade()]),
                parent()?,
            )
            .await?;
            bad.check(
                format!("{product:?} control {good:?}"),
                saved
                    && matches!(&good, Observed::Known(s)
                        if s.cumulative_filled.value() == "0.4" && s.confirmed_cancelled.value() == "0.6"),
            );
            let order_edits = [
                ("side", json!("SELL")),
                ("executedQty", json!("1.4")),
                ("executedQty", json!("-0.4")),
                ("symbol", json!("ETHUSDT")),
                ("clientOrderId", json!("cid-2")),
                ("orderId", json!(12)),
            ];
            for (key, value) in order_edits {
                let order = with(&binance_order(), key, Some(value.clone()));
                let (out, saved) =
                    binance(product, order, json!([binance_trade()]), parent()?).await?;
                bad.refused(format!("{product:?} order {key}={value}"), &out);
                bad.check(format!("{product:?} order {key}={value} saved"), !saved);
            }
            let sold = with(&binance_trade(), "side", Some(json!("SELL")));
            let resized = with(&binance_trade(), "qty", Some(json!("0.3")));
            for (label, trades) in [
                ("sell fill", json!([sold])),
                ("conflicting duplicate", json!([binance_trade(), resized])),
                ("null trades", Value::Null),
            ] {
                let (out, saved) = binance(product, binance_order(), trades, parent()?).await?;
                bad.refused(format!("{product:?} {label}"), &out);
                bad.check(format!("{product:?} {label} saved"), !saved);
            }
        }
        bad.finish()
    })
}

#[test]
fn binance_quote_budget_buy_refuses_overspend() -> TestResult {
    run(async {
        let order = |spent: &str| {
            json!({"symbol":"BTCUSDT","orderId":11,"clientOrderId":"cid-1","side":"BUY",
                "type":"MARKET","status":"FILLED","origQty":"0.001","executedQty":"0.001",
                "origQuoteOrderQty":"100","cummulativeQuoteQty":spent,"updateTime":1})
        };
        let fill = json!({"id":7,"orderId":11,"symbol":"BTCUSDT","price":"100000","qty":"0.001",
            "side":"BUY","time":NOW_SECS * 1000});
        let mut bad = Violations::default();
        for (spent, trusted) in [("100", true), ("100.01", false)] {
            let record = accepted_buy("BTC/USDT", "USDT", "100", "11")?;
            let (out, _) = binance(Product::Spot, order(spent), json!([fill]), record).await?;
            bad.check(
                format!("spent {spent}: {out:?}"),
                matches!(out, Observed::Known(_)) == trusted,
            );
        }
        bad.finish()
    })
}

#[test]
fn bybit_reconcile_refuses_other_category_side_and_overfill() -> TestResult {
    let order = json!({"orderId":"by-1","orderLinkId":"cid-1","symbol":"BTCUSDT","side":"Buy",
        "orderType":"Limit","orderStatus":"Cancelled","qty":"1","cumExecQty":"0.4","price":"90000"});
    let fill = json!({"execId":"e1","orderId":"by-1","orderLinkId":"cid-1","symbol":"BTCUSDT",
        "execQty":"0.4","execPrice":"90000","execTime":"1788064000000"});
    let cases = [
        ("control", "linear", "linear", order.clone(), fill.clone()),
        ("spot order", "spot", "linear", order.clone(), fill.clone()),
        ("spot fills", "linear", "spot", order.clone(), fill.clone()),
        (
            "sell order",
            "linear",
            "linear",
            with(&order, "side", Some(json!("Sell"))),
            fill.clone(),
        ),
        (
            "overfill",
            "linear",
            "linear",
            with(&order, "cumExecQty", Some(json!("1.4"))),
            with(&fill, "execQty", Some(json!("1.4"))),
        ),
        (
            "negative fill",
            "linear",
            "linear",
            order.clone(),
            with(&fill, "execQty", Some(json!("-0.4"))),
        ),
    ];
    run(async {
        let mut bad = Violations::default();
        for (label, order_category, fill_category, order, fill) in cases {
            let srv = Mock::ok(vec![
                bybit_page(order_category, json!([order])),
                bybit_page(fill_category, json!([fill])),
            ])?;
            let record = accepted_buy("BTC/USDT:USDT", "USDT", "1", "by-1")?;
            let target = BybitReconcileTarget::new(record.intent_key.clone(), "BTC/USDT:USDT");
            let ledger = Ledger::seeded(record);
            let out = broker(&srv.origin)?
                .bybit_reconcile_order(
                    &global_scope(Venue::Bybit, Product::Linear),
                    &target,
                    &ledger,
                    &clock()?,
                    deadline()?,
                )
                .await?;
            bad.check(
                format!("{label}: {out:?}"),
                matches!(out, Observed::Known(_)) == (label == "control"),
            );
        }
        bad.finish()
    })
}
