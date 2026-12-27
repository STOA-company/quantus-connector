//! NH and Kiwoom read and reconcile regressions.
use quantus_connector::{
    AttemptOutcome, KiwoomOrderLifecycleStatus, KiwoomReconcileTarget, Market, OrderLedgerPort,
    OrderSide,
};
use serde_json::{json, Value};

use crate::{
    configs::{
        assert_not_saved, deadline, instant, instrument, intent, known, ledger, seed_sending,
        seed_unanswered, unknown, Kr, NOW_SECS, TODAY,
    },
    env::Env,
    server::{Reply, TestResult},
};

const DAY: i64 = 86_400;

fn nh_page(body: &Value) -> Reply {
    Reply::json(body).with_headers("cts_flag: N\r\n")
}

#[test]
fn nh_kr_positions_without_a_holdings_list_are_unknown() -> TestResult {
    let env = Env::new(
        Kr::Nh,
        vec![
            nh_page(&json!({"rsp_cd": "00000", "Output_0": {}})),
            nh_page(&json!({"rsp_cd": "00000", "Output_0": {}, "Output_1": null})),
            nh_page(&json!({"rsp_cd": "00000", "Output_0": {}, "Output_1": []})),
        ],
    )?;
    let positions = || -> TestResult<_> {
        Ok(env
            .rt
            .block_on(env.broker.nh_positions(&env.kr, &env.clock, deadline()?))?)
    };
    assert_eq!(unknown(positions()?)?, "nh_kr_positions_invalid_output_1");
    assert_eq!(unknown(positions()?)?, "nh_kr_positions_invalid_output_1");
    assert!(known(positions()?)?.positions.is_empty());
    env.finish()?;
    Ok(())
}

#[test]
fn nh_us_position_refuses_more_sellable_than_held() -> TestResult {
    let page = |sellable: &str| {
        nh_page(&json!({"rsp_cd": "00000", "Output_0": {}, "Output_1": [{
            "fc_sec_trd_nat_cd": "200", "cur_cd": "USD", "iem_cd": "AAPL", "iem_nm": "Apple",
            "cns_bse_bnc_qty": "2", "sll_pbl_qty1": sellable, "fc_phs_uit_pr": "100",
            "fc_sec_end_pr": "110", "fc_eal_amt": "220"
        }]}))
    };
    let env = Env::new(Kr::Nh, vec![page("8"), page("2")])?;
    let positions = || -> TestResult<_> {
        Ok(env
            .rt
            .block_on(env.broker.nh_positions(&env.us, &env.clock, deadline()?))?)
    };
    assert_eq!(unknown(positions()?)?, "nh_us_sellable_exceeds_quantity");
    assert_eq!(known(positions()?)?.positions.len(), 1);
    env.finish()?;
    Ok(())
}

#[test]
fn nh_kr_quote_checks_the_symbol_echo_whatever_its_type() -> TestResult {
    let page = |code: Value| {
        Reply::json(&json!({"rsp_cd": "00000", "Output_0": {"iem_cd": code, "stck_prpr": 70000}}))
    };
    let env = Env::new(
        Kr::Nh,
        vec![
            page(json!(660)),
            page(json!("000660")),
            page(json!("005930")),
        ],
    )?;
    let inst = instrument(Market::Kr)?;
    let quote = || -> TestResult<_> {
        Ok(env
            .rt
            .block_on(env.broker.nh_quote(&env.kr, &inst, &env.clock, deadline()?))?)
    };
    assert_eq!(unknown(quote()?)?, "nh_kr_quote_symbol_mismatch");
    assert_eq!(unknown(quote()?)?, "nh_kr_quote_symbol_mismatch");
    assert_eq!(known(quote()?)?.quote.price.amount(), "70000");
    env.finish()?;
    Ok(())
}

#[test]
fn nh_order_lists_refuse_a_repeated_order_row() -> TestResult {
    let kr = |market_no: &str| {
        json!({
            "itg_orr_no": "00000000101", "org_itg_orr_no": "0", "mkt_orr_no": market_no,
            "iem_cd": "005930", "sby_dit_cd_nm": "매수", "nmn_pr_tp_cd_nm": "지정가",
            "orr_qty": "3", "tot_cns_qty": "1", "can_qty": "0", "ny_cns_qty": "2",
            "orr_pr": "70000", "rmt_mkt_cd": "KRX"
        })
    };
    let us = json!({
        "fc_sec_trd_nat_cd": "200", "orr_no": "0007101", "org_orr_no": "0", "iem_cd": "AAPL",
        "oss_sby_dit_cd": "2", "ahi_nmn_pr_tp_cd": "00", "orr_qty": "3", "cns_qty": "1",
        "can_qty": "0", "ny_cns_orr_qty": "2", "fc_orr_uit_pr": "185.50"
    });
    let env = Env::new(
        Kr::Nh,
        vec![
            nh_page(&json!({"rsp_cd": "00000", "Output_1": [kr("0000000901"), kr("0000000901")]})),
            nh_page(&json!({"rsp_cd": "00000", "Output_1": [kr("0000000901"), kr("0000000902")]})),
            nh_page(&json!({"rsp_cd": "00000", "Output_0": [us, us]})),
        ],
    )?;
    let kr_orders = || -> TestResult<_> {
        Ok(env.rt.block_on(env.broker.nh_orders(
            &env.kr,
            None,
            Some(TODAY),
            &env.clock,
            deadline()?,
        ))?)
    };
    assert_eq!(unknown(kr_orders()?)?, "nh_kr_order_duplicate_row");
    // One integrated order split over two venue numbers is not a repeat.
    assert_eq!(known(kr_orders()?)?.orders.len(), 2);
    let us_orders = env.rt.block_on(env.broker.nh_orders(
        &env.us,
        None,
        Some(TODAY),
        &env.clock,
        deadline()?,
    ))?;
    assert_eq!(unknown(us_orders)?, "nh_us_order_duplicate_row");
    env.finish()?;
    Ok(())
}

fn kiwoom_page(list: &str, rows: &[Value]) -> Reply {
    let mut body = json!({"return_code": 0});
    if let Some(map) = body.as_object_mut() {
        map.insert(list.to_owned(), json!(rows));
    }
    Reply::json(&body).with_headers("cont-yn: N\r\n")
}

fn kt00007(side: &str) -> Reply {
    let mut row = json!({
        "ord_no": "0000050", "stk_cd": "A005930", "trde_tp": "보통", "ord_qty": "3",
        "ord_uv": "70000", "ori_ord": "0000000", "stk_nm": "삼성전자", "cntr_qty": "1",
        "cntr_uv": "70000", "ord_remnq": "2", "mdfy_cncl": "", "dmst_stex_tp": "KRX",
        "cnfm_qty": "0"
    });
    if let Some(map) = row.as_object_mut().filter(|_| !side.is_empty()) {
        map.insert("io_tp_nm".to_owned(), json!(side));
    }
    kiwoom_page("acnt_ord_cntr_prps_dtl", &[row])
}

#[test]
fn kiwoom_reconcile_searches_the_day_the_order_was_recorded() -> TestResult {
    let env = Env::new(Kr::Kiwoom, vec![kt00007("현금매수")])?;
    let book = ledger()?;
    let key = intent("005930", OrderSide::Buy, 1);
    book.seed_accepted(&key, "0000050", "3", "KRW", instant(NOW_SECS - DAY)?)?;
    let target = KiwoomReconcileTarget::new(key, "0000050", "005930");
    known(env.rt.block_on(env.broker.kiwoom_reconcile_order(
        &env.kr,
        &target,
        &book,
        &env.clock,
        deadline()?,
    ))?)?;
    let seen = env.finish()?;
    let body: Value = serde_json::from_str(&seen.first().ok_or("no request")?.body)?;
    assert_eq!(body.get("ord_dt"), Some(&json!("20261117")));
    Ok(())
}

#[test]
fn kiwoom_reconcile_refuses_records_that_no_broker_row_can_prove() -> TestResult {
    let env = Env::new(Kr::Kiwoom, vec![kt00007("현금매수")])?;
    let book = ledger()?;
    let key = intent("005930", OrderSide::Buy, 1);
    let attempt = seed_sending(&env.rt, &book, &key, "3", "KRW")?;
    let target = KiwoomReconcileTarget::new(key.clone(), "0000050", "005930");
    let run = || -> TestResult<_> {
        Ok(env.rt.block_on(env.broker.kiwoom_reconcile_order(
            &env.kr,
            &target,
            &book,
            &env.clock,
            deadline()?,
        ))?)
    };
    assert_eq!(
        unknown(run()?)?,
        "kiwoom_reconcile_missing_ledger_timestamp"
    );
    let not_sent = AttemptOutcome::NotSent {
        reason: "refused_before_send".to_owned(),
        observed_at: instant(NOW_SECS)?,
    };
    env.rt
        .block_on(book.record_outcome(&key, attempt, &not_sent))?;
    assert_eq!(unknown(run()?)?, "kiwoom_reconcile_non_reconcilable_state");
    assert_not_saved(&book, &key)?;
    assert!(env.finish()?.is_empty());
    Ok(())
}

#[test]
fn kiwoom_reconcile_refuses_the_opposite_or_an_unproven_side() -> TestResult {
    let env = Env::new(
        Kr::Kiwoom,
        vec![kt00007("현금매도"), kt00007(""), kt00007("현금매수")],
    )?;
    let book = ledger()?;
    let key = intent("005930", OrderSide::Buy, 1);
    seed_unanswered(&env.rt, &book, &key, "3", "KRW")?;
    let target = KiwoomReconcileTarget::new(key.clone(), "0000050", "005930");
    let run = || -> TestResult<_> {
        Ok(env.rt.block_on(env.broker.kiwoom_reconcile_order(
            &env.kr,
            &target,
            &book,
            &env.clock,
            deadline()?,
        ))?)
    };
    assert_eq!(unknown(run()?)?, "kiwoom_reconcile_side_mismatch");
    assert_eq!(unknown(run()?)?, "kiwoom_reconcile_side_unproven");
    assert_not_saved(&book, &key)?;
    assert_eq!(known(run()?)?.cumulative_filled.value(), "1");
    env.finish()?;
    Ok(())
}

fn kiwoom_us_order(kind: &Value) -> Value {
    json!({
        "ord_cntr_tp": kind, "ord_no": "000000282", "crnc_code": "USD", "stk_cd": "AAPL",
        "slby_tp": "2", "frgn_trde_tp": "00", "ord_qty": "5", "cntr_qty": "0", "ord_remnq": "5",
        "mdfy_qty": "0", "cncl_qty": "0", "ord_uv": "200.0000", "cntr_uv": "0.0000"
    })
}

#[test]
fn kiwoom_us_open_orders_never_drop_an_unreadable_row() -> TestResult {
    let mut no_symbol = kiwoom_us_order(&json!("10"));
    no_symbol
        .as_object_mut()
        .and_then(|row| row.remove("stk_cd"))
        .ok_or("row has a symbol")?;
    let good = kiwoom_us_order(&json!("10"));
    let page = |rows: &[Value]| kiwoom_page("result_list", rows);
    let env = Env::new(
        Kr::Kiwoom,
        vec![
            page(&[kiwoom_us_order(&json!(10))]),
            page(&[kiwoom_us_order(&Value::Null)]),
            page(&[no_symbol]),
            page(&[good.clone(), good.clone()]),
            page(&[good, kiwoom_us_order(&json!("20"))]),
        ],
    )?;
    let open = || -> TestResult<_> {
        Ok(env.rt.block_on(env.broker.kiwoom_open_orders(
            &env.us,
            Some("AAPL"),
            &env.clock,
            deadline()?,
        ))?)
    };
    for _ in 0..3 {
        assert_eq!(
            unknown(open()?)?,
            "kiwoom_us_open_order_missing_kind_or_symbol"
        );
    }
    assert_eq!(unknown(open()?)?, "kiwoom_us_open_order_duplicate_row");
    assert_eq!(known(open()?)?.orders.len(), 1);
    env.finish()?;
    Ok(())
}

#[test]
fn kiwoom_kr_open_order_state_is_unknown_when_quantities_exceed_the_order() -> TestResult {
    let row = |filled: &str| {
        json!({
            "ord_no": "0000069", "stk_cd": "005930", "stk_nm": "삼성전자", "ord_qty": "3",
            "ord_pric": "+70000", "oso_qty": "2", "cntr_tot_amt": "210000",
            "orig_ord_no": "0000000", "io_tp_nm": "+매수", "trde_tp": "보통", "cntr_qty": filled
        })
    };
    let env = Env::new(
        Kr::Kiwoom,
        vec![
            kiwoom_page("oso", &[row("3")]),
            kiwoom_page("oso", &[row("1")]),
            kiwoom_page("oso", &[row("1"), row("1")]),
        ],
    )?;
    let open = || -> TestResult<_> {
        Ok(env.rt.block_on(env.broker.kiwoom_open_orders(
            &env.kr,
            None,
            &env.clock,
            deadline()?,
        ))?)
    };
    for expected in [
        KiwoomOrderLifecycleStatus::Unknown,
        KiwoomOrderLifecycleStatus::Partial,
    ] {
        let snapshot = known(open()?)?;
        assert_eq!(snapshot.orders.first().map(|o| o.status), Some(expected));
    }
    assert_eq!(unknown(open()?)?, "kiwoom_kr_open_order_duplicate_row");
    env.finish()?;
    Ok(())
}

#[test]
fn kiwoom_positions_refuse_a_symbol_counted_twice() -> TestResult {
    let kr = json!({
        "stk_cd": "A005930", "stk_nm": "삼성전자", "rmnd_qty": "3", "trde_able_qty": "2",
        "pur_pric": "68000", "cur_prc": "+70000", "evlt_amt": "210000"
    });
    let us = json!({
        "crnc_code": "USD", "stk_cd": "AAPL", "frgn_stk_nm": "Apple", "poss_qty": "10",
        "sell_alowq": "10", "frgn_stk_book_uv": "282.16", "now_pric": "275.24", "evlt_amt": "2752.4"
    });
    let env = Env::new(
        Kr::Kiwoom,
        vec![
            kiwoom_page("acnt_evlt_remn_indv_tot", &[kr.clone(), kr]),
            kiwoom_page("result_list", &[us.clone(), us]),
        ],
    )?;
    let read = |scope| -> TestResult<_> {
        Ok(env.rt.block_on(
            env.broker
                .kiwoom_positions(scope, None, &env.clock, deadline()?),
        )?)
    };
    assert_eq!(
        unknown(read(&env.kr)?)?,
        "kiwoom_kr_position_duplicate_symbol"
    );
    assert_eq!(
        unknown(read(&env.us)?)?,
        "kiwoom_us_position_duplicate_symbol"
    );
    env.finish()?;
    Ok(())
}

#[test]
fn kiwoom_quote_refuses_another_symbols_price() -> TestResult {
    let basic = |code: Value| {
        Reply::json(&json!({
            "stk_cd": code, "stex_tp": "ND", "cur_prc": "+70000", "base_pric": "70000",
            "base_close_pric": "70000", "trd_susp_tp": "0", "return_code": 0
        }))
    };
    let book = || Reply::json(&json!({"return_code": 0}));
    let env = Env::new(
        Kr::Kiwoom,
        vec![
            basic(json!("000660")),
            book(),
            basic(json!("MSFT")),
            book(),
            basic(json!("005930")),
            book(),
        ],
    )?;
    let quote = |scope, market| -> TestResult<_> {
        Ok(env.rt.block_on(env.broker.kiwoom_quote(
            scope,
            &instrument(market)?,
            &env.clock,
            deadline()?,
        ))?)
    };
    assert_eq!(
        unknown(quote(&env.kr, Market::Kr)?)?,
        "kiwoom_kr_quote_symbol_mismatch"
    );
    assert_eq!(
        unknown(quote(&env.us, Market::Us)?)?,
        "kiwoom_us_quote_symbol_mismatch"
    );
    let good = known(quote(&env.kr, Market::Kr)?)?;
    assert_eq!(good.quote.price.amount(), "70000");
    env.finish()?;
    Ok(())
}
