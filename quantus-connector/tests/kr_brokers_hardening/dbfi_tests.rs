//! DBFI read and reconcile regressions.
use qb_types::Secret;
use quantus_connector::{
    Broker, BrokerConfig, DbfiHistoryQuery, DbfiOrderLifecycleStatus, DbfiReconcileTarget, Market,
    OrderSide,
};
use rust_decimal::Decimal;
use serde_json::{json, Value};

use crate::{
    configs::{
        assert_not_saved, dbfi, deadline, instant, instrument, intent, known, ledger,
        seed_unanswered, unknown, Kr, NOW_SECS, TODAY,
    },
    env::Env,
    meritz_tests::with,
    server::{Reply, TestResult},
};

fn dbfi_page(list: &str, rows: &[Value]) -> Reply {
    let mut body = json!({"rsp_cd": "00000"});
    if let Some(map) = body.as_object_mut() {
        map.insert(list.to_owned(), json!(rows));
    }
    Reply::json(&body).with_headers("cont_yn: N\r\n")
}

fn dbfi_kr_order(filled: u64, open: u64, code: u64) -> Value {
    json!({
        "OrdNo": 77, "OrgOrdNo": 0, "IsuNo": "A005930", "OrdQty": 5, "AllExecQty": filled,
        "MrcAbleQty": open, "OrdTrxPtnCode": code
    })
}

#[test]
fn dbfi_reconcile_refuses_the_opposite_or_an_unproven_side() -> TestResult {
    let row = dbfi_kr_order(5, 0, 0);
    let env = Env::new(
        Kr::Dbfi,
        vec![
            dbfi_page("Out1", &[with(row.clone(), "BnsTpCode", Some(json!("1")))?]),
            dbfi_page("Out1", std::slice::from_ref(&row)),
            dbfi_page("Out1", &[with(row, "BnsTpCode", Some(json!("2")))?]),
        ],
    )?;
    let book = ledger()?;
    let key = intent("005930", OrderSide::Buy, 1);
    seed_unanswered(&env.rt, &book, &key, "5", "KRW")?;
    let target = DbfiReconcileTarget::new(key.clone(), "77", "005930");
    let run = || -> TestResult<_> {
        Ok(env.rt.block_on(env.broker.dbfi_reconcile_order(
            &env.kr,
            &target,
            &book,
            &env.clock,
            deadline()?,
        ))?)
    };
    assert_eq!(unknown(run()?)?, "dbfi_reconcile_side_mismatch");
    assert_eq!(unknown(run()?)?, "dbfi_reconcile_side_unproven");
    assert_not_saved(&book, &key)?;
    assert_eq!(known(run()?)?.cumulative_filled.value(), "5");
    env.finish()?;
    Ok(())
}

#[test]
fn dbfi_open_orders_keep_a_cancel_in_flight_and_drop_exact_repeats() -> TestResult {
    let open = dbfi_kr_order(1, 4, 0);
    let mut conflict = open.clone();
    conflict
        .as_object_mut()
        .and_then(|row| row.insert("MrcAbleQty".to_owned(), json!(3)))
        .ok_or("row has a remaining quantity")?;
    let env = Env::new(
        Kr::Dbfi,
        vec![
            dbfi_page("Out1", &[dbfi_kr_order(0, 0, 6)]),
            dbfi_page("Out1", &[dbfi_kr_order(5, 0, 0)]),
            dbfi_page("Out1", &[open.clone(), open.clone()]),
            dbfi_page("Out1", &[open, conflict]),
        ],
    )?;
    let read = || -> TestResult<_> {
        Ok(env.rt.block_on(
            env.broker
                .dbfi_open_orders(&env.kr, None, &env.clock, deadline()?),
        )?)
    };
    let in_flight = known(read()?)?;
    let status = in_flight.orders.first().map(|o| o.status);
    assert_eq!(status, Some(DbfiOrderLifecycleStatus::Unknown));
    assert!(known(read()?)?.orders.is_empty());
    assert_eq!(known(read()?)?.orders.len(), 1);
    assert_eq!(unknown(read()?)?, "dbfi_kr_row_duplicate_ord_no");
    env.finish()?;
    Ok(())
}

fn dbfi_us_order(open: u64, cancelled: u64) -> Value {
    json!({
        "OrdNo": 88, "OrgOrdNo": 0, "SymCode": "AAPL", "CrcyCode": "USD", "AstkOrdQty": 5,
        "AstkExecQty": 0, "AstkOrdRmqty": open, "AstkCncQty": cancelled, "OrdTrxPtnCode": "8",
        "AstkBnsTpCode": "2"
    })
}

#[test]
fn dbfi_us_history_drops_exact_repeats() -> TestResult {
    let row = dbfi_us_order(3, 2);
    let env = Env::new(Kr::Dbfi, vec![dbfi_page("Out", &[row.clone(), row])])?;
    let history = env.rt.block_on(env.broker.dbfi_transaction_history(
        &env.us,
        &DbfiHistoryQuery {
            start_date: Some(TODAY.to_owned()),
            end_date: Some(TODAY.to_owned()),
            ..DbfiHistoryQuery::all()
        },
        &env.clock,
        deadline()?,
    ))?;
    assert_eq!(known(history)?.orders.len(), 1);
    env.finish()?;
    Ok(())
}

#[test]
fn dbfi_growing_cancel_total_is_recorded_once_and_accepted_by_the_ledger() -> TestResult {
    let env = Env::new(
        Kr::Dbfi,
        vec![
            dbfi_page("Out", &[dbfi_us_order(3, 2)]),
            dbfi_page("Out", &[dbfi_us_order(0, 5)]),
            dbfi_page("Out", &[dbfi_us_order(0, 5)]),
        ],
    )?;
    let book = ledger()?;
    let key = intent("AAPL", OrderSide::Buy, 1);
    book.seed_accepted(&key, "88", "5", "USD", instant(NOW_SECS)?)?;
    let target = DbfiReconcileTarget::new(key, "88", "AAPL").with_date_range(TODAY, TODAY);
    for (cancelled, events) in [(2, 1), (5, 2), (5, 2)] {
        let snapshot = known(env.rt.block_on(env.broker.dbfi_reconcile_order(
            &env.us,
            &target,
            &book,
            &env.clock,
            deadline()?,
        ))?)?;
        let mut total = Decimal::ZERO;
        for cancel in snapshot.cancels.values() {
            total += cancel.qty.value().parse::<Decimal>()?;
        }
        assert_eq!(total, Decimal::from(cancelled));
        assert_eq!(snapshot.cancels.len(), events);
    }
    env.finish()?;
    Ok(())
}

#[test]
fn dbfi_order_book_refuses_a_price_without_a_quantity() -> TestResult {
    let book = |out: Value| Reply::json(&json!({"rsp_cd": "00000", "Out": out}));
    let env = Env::new(
        Kr::Dbfi,
        vec![
            book(json!({"AskPrc1": "70100", "BidPrc1": "69900"})),
            book(json!({"AskPrc1": "70100", "AskQty1": "3", "BidPrc1": "69900", "BidQty1": "4"})),
        ],
    )?;
    let inst = instrument(Market::Kr)?;
    let read = || -> TestResult<_> {
        Ok(env.rt.block_on(
            env.broker
                .dbfi_order_book(&env.kr, &inst, &env.clock, deadline()?),
        )?)
    };
    assert!(unknown(read()?)?.starts_with("dbfi_missing_"));
    known(read()?)?;
    env.finish()?;
    Ok(())
}

#[test]
fn dbfi_us_positions_refuse_an_unreadable_holdings_list() -> TestResult {
    for list in [Value::Null, json!({})] {
        let page = Reply::json(&json!({"rsp_cd": "00000", "Out1": [], "Out2": list}))
            .with_headers("cont_yn: N\r\n");
        let env = Env::new(Kr::Dbfi, vec![page])?;
        let positions =
            env.rt
                .block_on(env.broker.dbfi_positions(&env.us, &env.clock, deadline()?))?;
        assert_eq!(unknown(positions)?, "dbfi_us_positions_missing_out2");
        env.finish()?;
    }
    Ok(())
}

#[test]
fn dbfi_refuses_a_blank_or_padded_access_token() {
    for token in ["   ", " padded", "padded "] {
        let cfg = dbfi("http://127.0.0.1:1").with_access_token(Secret::new(token.to_owned()));
        assert!(Broker::read_only(BrokerConfig::new().with_dbfi(cfg)).is_err());
    }
}
