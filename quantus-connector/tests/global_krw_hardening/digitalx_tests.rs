//! DigitalX: balances, order lookups, budget conservation, and the write gate.
use qb_types::{Observed, Secret};
use quantus_connector::{
    digitalx_order_fingerprint, evaluate_digitalx_reconcile, ApprovalRecord, DigitalXConfig,
    DigitalXCredentials, DigitalXMyTrade, DigitalXNewOrderRequest, DigitalXOrderClient,
    DigitalXOrderDispatchOutcome, DigitalXOrderError, DigitalXOrderLookup, DigitalXOrderSnapshot,
    DigitalXOrderStatus, DigitalXOrderSubmitOutcome, DigitalXOrderType, DigitalXReadClient,
    DigitalXWriteGuard, DigitalXWritePolicy, Mode, OrderSide,
};
use serde_json::{json, Value};

use crate::support::{
    at, clock, deadline, dec, intent, run, with, Boxed, Ledger, Mock, TestResult, Violations,
    ACCOUNT, API_KEY, API_SECRET, NOW_SECS,
};

fn config(origin: &str) -> DigitalXConfig {
    DigitalXConfig::new(
        origin,
        DigitalXCredentials::new(
            Secret::new(API_KEY.to_owned()),
            Secret::new(API_SECRET.to_owned()),
        ),
    )
}

fn data(value: Value) -> Value {
    json!({"success":true,"data":value})
}

#[test]
fn balances_refuse_duplicate_and_negative_rows() -> TestResult {
    let row = json!({"currency":"krw","available":"5","tradeInUse":"2","withdrawalInUse":"0"});
    let cases = [
        ("control", json!([row]), true),
        ("empty", json!([]), true),
        ("null", Value::Null, false),
        ("duplicate", json!([row, row]), false),
        (
            "negative free",
            json!([with(&row, "available", Some(json!("-5")))]),
            false,
        ),
        (
            "offsetting locks",
            json!([with(&row, "withdrawalInUse", Some(json!("-1")))]),
            false,
        ),
    ];
    run(async {
        let mut bad = Violations::default();
        for (label, rows, trusted) in cases {
            let srv = Mock::ok(vec![data(rows)])?;
            let out = DigitalXReadClient::new(config(&srv.origin))?
                .balances(Mode::Demo, &clock()?, deadline()?)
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
fn order_lookup_refuses_other_orders_and_missing_fills() -> TestResult {
    let order = json!({"orderId":"101","clientOrderId":"cid-1","symbol":"btc_krw","side":"buy",
        "orderType":"limit","qty":"1","price":"100","filledQty":"0.4","status":"canceled"});
    let by_id = DigitalXOrderLookup::OrderId("101".to_owned());
    let by_cid = DigitalXOrderLookup::ClientOrderId("cid-1".to_owned());
    let open = with(&order, "status", Some(json!("open")));
    let cases = [
        ("id", &by_id, order.clone(), true),
        ("cid", &by_cid, order.clone(), true),
        (
            "open without fills",
            &by_id,
            with(&open, "filledQty", None),
            true,
        ),
        (
            "other id",
            &by_id,
            with(&order, "orderId", Some(json!("102"))),
            false,
        ),
        (
            "other cid",
            &by_cid,
            with(&order, "clientOrderId", Some(json!("cid-2"))),
            false,
        ),
        (
            "other symbol",
            &by_id,
            with(&order, "symbol", Some(json!("eth_krw"))),
            false,
        ),
        (
            "cancelled without fills",
            &by_id,
            with(&order, "filledQty", None),
            false,
        ),
        (
            "negative fills",
            &by_id,
            with(&order, "filledQty", Some(json!("-1"))),
            false,
        ),
        ("no quantity", &by_id, with(&order, "qty", None), false),
    ];
    run(async {
        let mut bad = Violations::default();
        for (label, lookup, reply, trusted) in cases {
            let srv = Mock::ok(vec![data(reply)])?;
            let out = DigitalXReadClient::new(config(&srv.origin))?
                .order(Mode::Demo, "BTC/KRW", lookup, &clock()?, deadline()?)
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
fn ticker_refuses_other_symbols_and_malformed_prices() -> TestResult {
    let row = json!({"symbol":"btc_krw","close":"100","bestBidPrice":"99"});
    let cases = [
        ("control", row.clone(), true),
        (
            "other symbol",
            with(&row, "symbol", Some(json!("eth_krw"))),
            false,
        ),
        ("zero close", with(&row, "close", Some(json!("0"))), false),
        (
            "malformed bid",
            with(&row, "bestBidPrice", Some(json!("n/a"))),
            false,
        ),
    ];
    run(async {
        let mut bad = Violations::default();
        for (label, row, trusted) in cases {
            let srv = Mock::ok(vec![data(json!([row]))])?;
            let out = DigitalXReadClient::new(config(&srv.origin))?
                .ticker(Mode::Demo, "BTC/KRW", deadline()?)
                .await?;
            bad.check(
                format!("{label}: {out:?}"),
                matches!(out, Observed::Known(_)) == trusted,
            );
        }
        let srv = Mock::ok(vec![data(json!({"bids":[]}))])?;
        let out = DigitalXReadClient::new(config(&srv.origin))?
            .order_book(Mode::Demo, "BTC/KRW", deadline()?)
            .await?;
        bad.refused("book without asks", &out);
        bad.finish()
    })
}

/// A filled 100,000 KRW market buy that bought 0.002 BTC.
fn budget_buy() -> Boxed<DigitalXOrderSnapshot> {
    Ok(DigitalXOrderSnapshot {
        order_id: "101".to_owned(),
        client_order_id: None,
        symbol: "BTC/KRW".to_owned(),
        side: Some(OrderSide::Buy),
        order_type: Some(DigitalXOrderType::Market),
        amount_base: None,
        amount_quote: Some(dec("100000")?),
        cost_quote: Some(dec("100000")?),
        price: None,
        filled_base: dec("0.002")?,
        remaining_base: Some(dec("0")?),
        status: DigitalXOrderStatus::Filled,
        raw_status: "filled".to_owned(),
        created_at_ms: 1,
    })
}

fn trade() -> Boxed<DigitalXMyTrade> {
    Ok(DigitalXMyTrade {
        trade_id: "t1".to_owned(),
        order_id: "101".to_owned(),
        symbol: "BTC/KRW".to_owned(),
        side: Some(OrderSide::Buy),
        price: dec("50000000")?,
        qty: dec("0.002")?,
        fee_qty: dec("0")?,
        fee_currency: "krw".to_owned(),
        traded_at_ms: 1,
    })
}

#[test]
fn budget_buy_needs_a_proven_cost_within_budget() -> TestResult {
    let mut bad = Violations::default();
    let good = evaluate_digitalx_reconcile(&budget_buy()?, &[trade()?]);
    bad.check(
        format!("control {good:?}"),
        matches!(good, Observed::Known(_)),
    );
    let mut overspent = budget_buy()?;
    overspent.cost_quote = Some(dec("100001")?);
    let mut unknown_cost = budget_buy()?;
    unknown_cost.cost_quote = None;
    let mut unknown_budget = budget_buy()?;
    unknown_budget.amount_quote = None;
    for (label, order) in [
        ("overspent", overspent),
        ("cost missing", unknown_cost),
        ("budget missing", unknown_budget),
    ] {
        bad.refused(label, &evaluate_digitalx_reconcile(&order, &[trade()?]));
    }
    let mut sold = trade()?;
    sold.side = Some(OrderSide::Sell);
    bad.refused(
        "sell fill",
        &evaluate_digitalx_reconcile(&budget_buy()?, &[sold]),
    );
    let mut smaller = trade()?;
    smaller.qty = dec("0.001")?;
    let conflicting = [trade()?, smaller];
    bad.refused(
        "conflicting duplicate",
        &evaluate_digitalx_reconcile(&budget_buy()?, &conflicting),
    );
    bad.finish()
}

#[test]
fn write_gate_refuses_future_approval_and_exact_expiry() -> TestResult {
    let request = DigitalXNewOrderRequest {
        symbol: "BTC/KRW".to_owned(),
        side: OrderSide::Buy,
        order_type: DigitalXOrderType::Limit,
        amount: dec("0.001")?,
        price: Some(dec("50000000")?),
        time_in_force: None,
        best_nth: None,
        stp: None,
        price_protection: None,
        price_protection_percent: None,
        client_order_id: Some("cid-1".to_owned()),
        reference_price: None,
    };
    // (label, approved_at, expires_at, generation, echoed client id, expected wire calls)
    let cases = [
        ("control", NOW_SECS, NOW_SECS + 60, 1, "cid-1", 1),
        ("echoed other id", NOW_SECS, NOW_SECS + 60, 1, "cid-2", 1),
        (
            "future approval",
            NOW_SECS + 1,
            NOW_SECS + 60,
            1,
            "cid-1",
            0,
        ),
        ("expired now", NOW_SECS, NOW_SECS, 1, "cid-1", 0),
        ("generation zero", NOW_SECS, NOW_SECS + 60, 0, "cid-1", 0),
    ];
    run(async {
        let mut bad = Violations::default();
        for (label, approved, expires, generation, echo, calls) in cases {
            let srv = Mock::ok(vec![data(json!({"orderId":"101","clientOrderId":echo}))])?;
            let key = intent("BTC/KRW", OrderSide::Buy, 1);
            let policy = DigitalXWritePolicy {
                account_id: ACCOUNT.to_owned(),
                mode: Mode::Demo,
                allow_orders: true,
                dry_run: false,
                revoked: false,
                generation,
                max_notional: dec("100000")?,
                expires_at: at(expires)?,
            };
            let approval = ApprovalRecord {
                intent_key: key.clone(),
                fingerprint: digitalx_order_fingerprint(&key, &request)?,
                generation,
                approval_ref: "apr-test".to_owned(),
                approved_at: at(approved)?,
            };
            let guard = DigitalXWriteGuard {
                policy: &policy,
                approval: &approval,
                intent_key: &key,
                request_id: "req-test",
            };
            let out = DigitalXOrderClient::new(config(&srv.origin))?
                .submit_order(&guard, &request, &Ledger::default(), &clock()?, deadline()?)
                .await;
            let accepted = matches!(&out, Ok(DigitalXOrderSubmitOutcome::Dispatched { outcome, .. })
                if matches!(outcome.as_ref(), DigitalXOrderDispatchOutcome::AcceptedPending { .. }));
            bad.check(
                format!("{label}: {out:?}"),
                accepted == (label == "control"),
            );
            bad.check(format!("{label} wire calls"), srv.requests().len() == calls);
            bad.check(
                format!("{label} refusal kind: {out:?}"),
                calls == 1
                    || matches!(
                        out,
                        Err(DigitalXOrderError::PolicyRejected { .. }
                            | DigitalXOrderError::ApprovalRejected { .. })
                    ),
            );
        }
        bad.finish()
    })
}
