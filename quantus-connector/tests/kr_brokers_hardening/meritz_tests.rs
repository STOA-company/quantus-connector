//! Meritz read, token, and reconcile regressions.
use qb_types::Secret;
use quantus_connector::{
    issue_meritz_token, MeritzReconcileTarget, MeritzTokenIssueRequest, OrderSide,
};
use serde_json::{json, Value};

use crate::{
    configs::{
        clock, deadline, instant, intent, known, ledger, quantities, runtime, unknown, Kr, APP_KEY,
        APP_SECRET, NOW_SECS, TODAY,
    },
    env::Env,
    server::{Loopback, Reply, TestResult},
};

pub fn with(mut row: Value, field: &str, value: Option<Value>) -> TestResult<Value> {
    let map = row.as_object_mut().ok_or("row is an object")?;
    match value {
        Some(value) => map.insert(field.to_owned(), value),
        None => map.remove(field),
    };
    Ok(row)
}

pub fn meritz_page(rows: &[Value]) -> Reply {
    Reply::json(&json!({"rsp_cd": "5766", "tr_cont": "0", "data": rows}))
}

fn kr_holding() -> Value {
    json!({
        "iscd": "A005930", "isnm": "삼성전자", "pros_trgt_cls_code": "1",
        "mksc_cls_name": "주식일반", "rmnd_qty": 10, "byng_unpr": "68000", "psnt_prc": "70000",
        "vltn_amt": 700_000
    })
}

fn us_holding() -> Value {
    json!({
        "ovrs_stck_symb_iscd": "AAPL", "iscd": "AAPL.OQ", "isnm": "Apple", "rmnd_clcd": "1",
        "ovrs_stck_mrkt_tr_cls_code": "0537", "crcd": "USD", "rmnd_dqty": "2",
        "seln_able_dqty": "2", "avrg_unpr": "180", "psnt_prc": "200", "frcr_vltn_amt": "400"
    })
}

/// Meritz side codes: `1` sell, `2` buy.
pub fn meritz_kr_order(side: &str, [qty, filled, open]: [u64; 3]) -> Value {
    json!({
        "oder_no": 1001, "orgl_oder_no": 0, "rctf_cncl_cls_code": "1", "iscd": "A005930",
        "deal_cls_code": side, "odqt": qty, "total_cntg_qty": filled, "ncnt_qty": open,
        "oder_pros_stat_cls_code": "2", "oder_unpr": "70000", "cntg_unpr": "70000",
        "oder_cls_code": "01"
    })
}

fn meritz_us_order(no: u64, parent: u64, kind: &str, qty: &str, stat: &str) -> Value {
    json!({
        "oder_date": TODAY, "oder_no": no, "orgl_oder_no": parent, "iscd": "AAPL.OQ",
        "seln_byov_clcd": "2", "oder_dqty": qty, "ovrs_stck_oder_prc": "190.00",
        "cntg_dqty": "0", "cntg_crnc_prc": "0", "ncnt_odqt": 0, "crcd": "USD",
        "ovrs_stck_oder_stat_cls_code": stat, "oder_rctf_cncl_cls_code": kind,
        "ovrs_stck_mrkt_tr_cls_code": "0537", "aspr_type_code": "2"
    })
}

#[test]
fn meritz_reserves_sellable_for_orders_whose_side_is_not_reported() -> TestResult {
    let order = meritz_kr_order("1", [10, 0, 10]);
    let env = Env::new(
        Kr::Meritz,
        vec![
            meritz_page(&[kr_holding()]),
            meritz_page(&[with(order.clone(), "deal_cls_code", None)?]),
            meritz_page(&[kr_holding()]),
            meritz_page(&[with(order, "deal_cls_code", Some(json!("2")))?]),
        ],
    )?;
    for expected in ["0", "10"] {
        let snapshot = known(env.rt.block_on(env.broker.meritz_positions(
            &env.kr,
            &env.clock,
            deadline()?,
        ))?)?;
        let sellable = snapshot.positions.first().map(|p| p.sellable.value());
        assert_eq!(sellable.as_deref(), Some(expected));
    }
    env.finish()?;
    Ok(())
}

#[test]
fn meritz_order_rows_without_a_readable_kind_are_unknown() -> TestResult {
    let kr = meritz_kr_order("2", [3, 0, 3]);
    let us = meritz_us_order(4001, 0, "0", "3", "0");
    let (kr_key, us_key) = ("rctf_cncl_cls_code", "oder_rctf_cncl_cls_code");
    let env = Env::new(
        Kr::Meritz,
        vec![
            meritz_page(&[with(kr.clone(), kr_key, None)?]),
            meritz_page(&[with(kr.clone(), kr_key, Some(json!(1)))?]),
            meritz_page(&[with(kr, kr_key, Some(json!("9")))?]),
            meritz_page(&[with(us.clone(), us_key, None)?]),
            meritz_page(&[us]),
        ],
    )?;
    let orders = |scope| -> TestResult<_> {
        Ok(env.rt.block_on(
            env.broker
                .meritz_orders(scope, None, &env.clock, deadline()?),
        )?)
    };
    for _ in 0..3 {
        assert_eq!(
            unknown(orders(&env.kr)?)?,
            "meritz_kr_invalid_rctf_cncl_cls_code"
        );
    }
    assert_eq!(
        unknown(orders(&env.us)?)?,
        "meritz_us_invalid_rctf_cncl_cls_code"
    );
    assert_eq!(known(orders(&env.us)?)?.orders.len(), 1);
    env.finish()?;
    Ok(())
}

#[test]
fn meritz_holdings_that_cannot_be_classified_are_unknown() -> TestResult {
    let kr_bad = with(kr_holding(), "mksc_cls_name", None)?;
    let kr_credit = with(kr_holding(), "mksc_cls_name", Some(json!("신용")))?;
    let us_bad = with(us_holding(), "rmnd_clcd", None)?;
    let empty = || meritz_page(&[]);
    let env = Env::new(
        Kr::Meritz,
        vec![
            meritz_page(&[kr_bad]),
            empty(),
            meritz_page(&[kr_credit, kr_holding()]),
            empty(),
            meritz_page(&[us_bad]),
            meritz_page(&[us_holding()]),
        ],
    )?;
    let read = |scope| -> TestResult<_> {
        Ok(env
            .rt
            .block_on(env.broker.meritz_positions(scope, &env.clock, deadline()?))?)
    };
    assert_eq!(
        unknown(read(&env.kr)?)?,
        "meritz_kr_holding_unclassified_row"
    );
    assert_eq!(known(read(&env.kr)?)?.positions.len(), 1);
    assert_eq!(
        unknown(read(&env.us)?)?,
        "meritz_us_holding_unclassified_row"
    );
    assert_eq!(known(read(&env.us)?)?.positions.len(), 1);
    env.finish()?;
    Ok(())
}

#[test]
fn meritz_missing_list_or_truncated_page_is_not_a_complete_answer() -> TestResult {
    let env = Env::new(
        Kr::Meritz,
        vec![
            Reply::json(&json!({"rsp_cd": "5766", "tr_cont": "0"})),
            Reply::json(&json!({"rsp_cd": "5766", "tr_cont": "0", "data": null})),
            Reply::json(&json!({"rsp_cd": "5762", "data": [meritz_kr_order("2", [3, 0, 3])]})),
            Reply::json(&json!({"rsp_cd": "5820", "tr_cont": "0"})),
        ],
    )?;
    let orders = || -> TestResult<_> {
        Ok(env.rt.block_on(
            env.broker
                .meritz_orders(&env.kr, None, &env.clock, deadline()?),
        )?)
    };
    assert_eq!(unknown(orders()?)?, "meritz_list_data_missing");
    assert_eq!(unknown(orders()?)?, "meritz_list_data_missing");
    assert_eq!(unknown(orders()?)?, "meritz_truncated_page_without_tr_cont");
    assert!(known(orders()?)?.orders.is_empty());
    env.finish()?;
    Ok(())
}

#[test]
fn meritz_cancel_events_add_up_after_a_session_end_auto_cancel() -> TestResult {
    let child = meritz_us_order(4002, 4001, "2", "2", "0");
    let env = Env::new(
        Kr::Meritz,
        vec![meritz_page(&[
            meritz_us_order(4001, 0, "0", "5", "3"),
            child,
        ])],
    )?;
    let book = ledger()?;
    let key = intent("AAPL", OrderSide::Buy, 1);
    book.seed_accepted(&key, "4001", "5", "USD", instant(NOW_SECS)?)?;
    let target = MeritzReconcileTarget::new(key, "4001", "AAPL");
    let snapshot = known(env.rt.block_on(env.broker.meritz_reconcile_order(
        &env.us,
        &target,
        &book,
        &env.clock,
        deadline()?,
    ))?)?;
    assert_eq!(quantities(&snapshot), ["5", "0", "5", "0"]);
    let events: Vec<_> = snapshot.cancels.values().map(|c| c.qty.value()).collect();
    assert_eq!(events, ["2", "3"]);
    env.finish()?;
    Ok(())
}

#[test]
fn meritz_token_in_a_failed_reply_is_not_accepted() -> TestResult {
    let body = r#"{"access_token":"synth-issued","token_type":"Bearer","expires_in":86400}"#;
    let server = Loopback::start(vec![Reply::raw(500, body), Reply::raw(200, body)])?;
    let request = MeritzTokenIssueRequest::mock(
        &server.origin,
        Secret::new(APP_KEY.to_owned()),
        Secret::new(APP_SECRET.to_owned()),
    );
    let (rt, clk) = (runtime()?, clock()?);
    let failed = rt.block_on(issue_meritz_token(&request, &clk, deadline()?))?;
    assert_eq!(unknown(failed)?, "meritz_unexpected_http_status_500");
    known(rt.block_on(issue_meritz_token(&request, &clk, deadline()?))?)?;
    server.finish()?;
    Ok(())
}
