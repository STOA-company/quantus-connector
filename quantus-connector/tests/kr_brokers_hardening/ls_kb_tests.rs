//! LS and KB read and reconcile regressions.
use quantus_connector::{KbReconcileTarget, LsReconcileTarget, OrderSide};
use rust_decimal::Decimal;
use serde_json::{json, Value};

use crate::{
    configs::{
        assert_not_saved, deadline, instant, intent, kb, known, ledger, unknown, Kr, ACCOUNT,
        NOW_SECS, TODAY,
    },
    env::Env,
    server::{Reply, TestResult},
};

/// LS side codes: `01` sell, `02` buy.
pub fn ls_us_page(side_code: &str, [qty, filled, open]: [u64; 3]) -> Reply {
    Reply::json(&json!({
        "rsp_cd": "00000", "rsp_msg": "OK",
        "COSAQ00102OutBlock3": [{
            "OrdNo": "8901", "OrgOrdNo": "0", "OrdPtnCode": side_code, "OrdMktCode": "82",
            "ShtnIsuNo": "AAPL", "CrcyCode": "USD", "OrdQty": qty, "AllExecQty": filled,
            "UnercQty": open, "CnfQty": 0, "AcntNo": ACCOUNT
        }]
    }))
    .with_headers("tr_cont: N\r\ntr_cont_key: \r\n")
}

pub fn kb_page(body: &Value) -> Reply {
    Reply::json(&json!({
        "dataHeader": {
            "resultCode": "200", "resultMessage": "정상", "processFlag": "A", "processCode": "0011"
        },
        "dataBody": body
    }))
}

/// KB side codes: `01` sell, `02` buy.
pub fn kb_us_order(side_code: &str, [qty, filled, open]: [&str; 3]) -> Value {
    json!({
        "crncy_cd": "USD", "frex_ccd": "NAS", "shrt_is_cd": "AAPL", "ordr_no": "0008901",
        "orgn_ordr_no": "0000000000", "etc_trd_ccd": side_code, "frgn_ordr_q_p6": qty,
        "ccls_q_p6": filled, "nccls_q_p6": open, "frgn_ordr_prc_p6": "190.5",
        "frgn_ccls_prc_p6": "190.5", "dl_clsf_nm": "", "ordr_st_nm": "주문접수", "rfsl_rsn": ""
    })
}

pub fn kb_us_orders(rows: &[Value]) -> Reply {
    kb_page(&json!({"grid_cnt": rows.len().to_string(), "nxt_key": "", "Record1": rows}))
}

#[test]
fn ls_us_reconcile_refuses_a_row_for_the_opposite_side() -> TestResult {
    let env = Env::new(
        Kr::Ls,
        vec![ls_us_page("01", [4, 4, 0]), ls_us_page("02", [4, 4, 0])],
    )?;
    let book = ledger()?;
    let key = intent("AAPL", OrderSide::Buy, 1);
    book.seed_accepted(&key, "8901", "4", "USD", instant(NOW_SECS)?)?;
    let target = LsReconcileTarget::new(key.clone(), "8901", "AAPL").with_ord_dt(TODAY);
    let run = || -> TestResult<_> {
        Ok(env.rt.block_on(env.broker.ls_reconcile_order(
            &env.us,
            &target,
            &book,
            &env.clock,
            deadline()?,
        ))?)
    };
    assert_eq!(unknown(run()?)?, "ls_reconcile_side_mismatch");
    assert_not_saved(&book, &key)?;
    assert_eq!(known(run()?)?.cumulative_filled.value(), "4");
    env.finish()?;
    Ok(())
}

#[test]
fn ls_verified_account_number_is_absent_from_debug_output() -> TestResult {
    let page = Reply::json(&json!({
        "rsp_cd": "00000", "rsp_msg": "OK",
        "CSPAQ12200OutBlock1": {"AcntNo": ACCOUNT},
        "CSPAQ12200OutBlock2": {
            "Dps": 1, "BalEvalAmt": 1, "DpsastTotamt": 2, "MnyOrdAbleAmt": 1
        }
    }));
    let env = Env::new(Kr::Ls, vec![page])?;
    let verified = known(env.rt.block_on(env.broker.ls_verify_account(
        &env.kr,
        &env.clock,
        deadline()?,
    ))?)?;
    assert_eq!(verified.account_no, ACCOUNT);
    assert!(!format!("{verified:?}").contains(ACCOUNT));
    env.finish()?;
    Ok(())
}

#[test]
fn kb_us_reconcile_refuses_a_row_for_the_opposite_side() -> TestResult {
    let filled = ["4", "4", "0"];
    let env = Env::new(
        Kr::Kb,
        vec![
            kb_us_orders(&[kb_us_order("01", filled)]),
            kb_us_orders(&[kb_us_order("02", filled)]),
        ],
    )?;
    let book = ledger()?;
    let key = intent("AAPL", OrderSide::Buy, 1);
    book.seed_accepted(&key, "0008901", "4", "USD", instant(NOW_SECS)?)?;
    let target = KbReconcileTarget {
        intent_key: key.clone(),
        order_id: "0008901".to_owned(),
        symbol: "AAPL".to_owned(),
    };
    let run = || -> TestResult<_> {
        Ok(env.rt.block_on(env.broker.kb_reconcile_order(
            &env.us,
            &target,
            &book,
            &env.clock,
            deadline()?,
        ))?)
    };
    assert_eq!(unknown(run()?)?, "kb_reconcile_side_mismatch");
    assert_not_saved(&book, &key)?;
    assert_eq!(known(run()?)?.cumulative_filled.value(), "4");
    env.finish()?;
    Ok(())
}

#[test]
fn kb_us_orders_never_drop_a_row_with_an_unreadable_currency_or_venue() -> TestResult {
    let edit = |field: &str, value: Option<Value>| -> TestResult<Reply> {
        let mut row = kb_us_order("02", ["4", "0", "4"]);
        let map = row.as_object_mut().ok_or("row is an object")?;
        match value {
            Some(value) => map.insert(field.to_owned(), value),
            None => map.remove(field),
        };
        Ok(kb_us_orders(&[row]))
    };
    let cases = [
        (edit("crncy_cd", None)?, "kb_spqm2204_missing_crncy_cd"),
        (
            edit("crncy_cd", Some(json!(840)))?,
            "kb_spqm2204_missing_crncy_cd",
        ),
        (edit("frex_ccd", None)?, "kb_spqm2204_missing_frex_ccd"),
        (
            edit("frex_ccd", Some(json!("XXX")))?,
            "kb_spqm2204_unknown_frex_ccd",
        ),
    ];
    let (mut replies, reasons): (Vec<_>, Vec<_>) = cases.into_iter().unzip();
    replies.push(edit("crncy_cd", Some(json!("HKD")))?);
    let env = Env::new(Kr::Kb, replies)?;
    let orders = || -> TestResult<_> {
        Ok(env
            .rt
            .block_on(env.broker.kb_orders(&env.us, None, &env.clock, deadline()?))?)
    };
    for expected in reasons {
        assert_eq!(unknown(orders()?)?, expected);
    }
    // A row that names another currency is still skipped.
    assert!(known(orders()?)?.orders.is_empty());
    env.finish()?;
    Ok(())
}

#[test]
fn kb_us_position_refuses_more_sellable_than_held() -> TestResult {
    let page = |sellable: &str| {
        kb_page(&json!({"grid_cnt2": "1", "nxt_key": "", "Record2": [{
            "is_cd": "AAPL", "mkt_clsf": "NAS", "crncy_clsf_nm": "USD", "ln_dt": "",
            "mtrt_dt": "", "is_nm": "Apple", "frgn_hld_q_p6": "2.000000",
            "frgn_ordr_psbl_q_p6": sellable, "now_prc_p4": "200.5000", "byng_avr_prc_p4": "180.0000"
        }]}))
    };
    let env = Env::new(
        Kr::Kb,
        vec![page("5.000000"), page("5.000000"), page("2.000000")],
    )?;
    let positions = env
        .rt
        .block_on(env.broker.kb_positions(&env.us, &env.clock, deadline()?))?;
    assert_eq!(unknown(positions)?, "kb_us_pos_sellable_exceeds_quantity");
    let sellable = || -> TestResult<_> {
        Ok(env.rt.block_on(env.broker.kb_sellable_quantity(
            &env.us,
            "AAPL",
            &env.clock,
            deadline()?,
        ))?)
    };
    assert_eq!(unknown(sellable()?)?, "kb_us_pos_sellable_exceeds_quantity");
    assert_eq!(known(sellable()?)?, Decimal::from(2));
    env.finish()?;
    Ok(())
}

#[test]
fn kb_bound_account_is_absent_from_debug_output() -> TestResult {
    let cfg = kb("http://127.0.0.1:1");
    assert!(!format!("{cfg:?}").contains(ACCOUNT));
    let client = quantus_connector::KbOrderClient::new(cfg)?;
    assert!(!format!("{client:?}").contains(ACCOUNT));
    Ok(())
}
