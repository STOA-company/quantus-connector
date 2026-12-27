//! Cross-broker matrix: `filled + cancelled + open == accepted`, order identity, and exact numbers.
use qb_types::{Currency, Observed, Price, Qty};
use quantus_connector::{
    DbfiReconcileTarget, KbReconcileTarget, KisDailyOrderQuery, KisOrderStatus,
    KiwoomReconcileTarget, LsReconcileTarget, MeritzReconcileTarget, NhReconcileTarget, OrderSide,
    TossReconcileTarget,
};
use serde_json::{json, Value};

use crate::{
    configs::{
        assert_not_saved, deadline, instant, intent, ledger, quantities, Kr, KR_BROKERS, NOW_SECS,
        TODAY,
    },
    env::Env,
    ls_kb_tests::kb_page,
    meritz_tests::{meritz_kr_order, meritz_page},
    pg_faithful_ledger::PgFaithfulTestLedger,
    server::{Reply, TestResult},
};

/// Quantities exactly as they are placed in the vendor row.
pub struct Row {
    symbol: &'static str,
    order: &'static str,
    qty: Value,
    filled: Value,
    open: Value,
}

pub fn order_id(venue: Kr) -> &'static str {
    match venue {
        Kr::Nh => "mkt:0008901",
        Kr::Kiwoom | Kr::Kb => "0008901",
        Kr::Kis | Kr::Ls | Kr::Meritz | Kr::Dbfi | Kr::Toss => "8901",
    }
}

/// One KR order row in the vendor's own shape. Brokers that send JSON numbers get numbers.
pub fn page(venue: Kr, row: &Row) -> Reply {
    let (symbol, order) = (row.symbol, row.order);
    let coded = format!("A{symbol}");
    let text = |value: &Value| {
        value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned)
    };
    let (qty, filled, open) = (text(&row.qty), text(&row.filled), text(&row.open));
    match venue {
        Kr::Kis => Reply::json(&json!({
            "rt_cd": "0", "ctx_area_fk100": "", "ctx_area_nk100": "", "output2": {},
            "output1": [{
                "ord_dt": TODAY, "odno": order, "orgn_odno": "", "pdno": symbol, "ord_qty": qty,
                "tot_ccld_qty": filled, "rmn_qty": open, "cncl_yn": "N"
            }]
        })),
        Kr::Nh => Reply::json(&json!({
            "rsp_cd": "00000",
            "Output_1": [{
                "itg_orr_no": "00000000101", "org_itg_orr_no": "0", "mkt_orr_no": order,
                "iem_cd": symbol, "sby_dit_cd_nm": "매수", "nmn_pr_tp_cd_nm": "지정가",
                "orr_qty": qty, "tot_cns_qty": filled, "can_qty": "0", "ny_cns_qty": open,
                "orr_pr": "70000", "rmt_mkt_cd": "KRX"
            }]
        }))
        .with_headers("cts_flag: N\r\n"),
        Kr::Kiwoom => Reply::json(&json!({
            "return_code": 0,
            "acnt_ord_cntr_prps_dtl": [{
                "ord_no": order, "stk_cd": coded, "trde_tp": "보통", "ord_qty": qty,
                "ord_uv": "70000", "ori_ord": "0000000", "io_tp_nm": "현금매수",
                "cntr_qty": filled, "cntr_uv": "70000", "ord_remnq": open, "mdfy_cncl": "",
                "cnfm_qty": "0", "dmst_stex_tp": "KRX"
            }]
        }))
        .with_headers("cont-yn: N\r\n"),
        Kr::Ls => Reply::json(&json!({
            "rsp_cd": "00000", "t0425OutBlock": {"cts_ordno": ""},
            "t0425OutBlock1": [{
                "ordno": order, "orgordno": "0", "expcode": symbol, "qty": row.qty,
                "cheqty": row.filled, "ordrem": row.open, "price": 70000, "cfmqty": 0
            }]
        }))
        .with_headers("tr_cont: N\r\ntr_cont_key: \r\n"),
        Kr::Kb => kb_page(&json!({
            "grid_cnt1": "1", "nxt_key": "",
            "Record1": [{
                "ordr_no": order, "stnd_is_no": symbol, "ordr_q": qty, "tl_ccls_q": filled,
                "nccls_q": open, "ordr_uprc": "70000", "ccls_uprc": "70000", "rfsl_rsn_nm": ""
            }]
        })),
        Kr::Meritz => {
            let mut wire = meritz_kr_order("2", [0, 0, 0]);
            if let Some(map) = wire.as_object_mut() {
                map.insert("oder_no".to_owned(), json!(order));
                map.insert("iscd".to_owned(), json!(coded));
                map.insert("odqt".to_owned(), row.qty.clone());
                map.insert("total_cntg_qty".to_owned(), row.filled.clone());
                map.insert("ncnt_qty".to_owned(), row.open.clone());
            }
            meritz_page(&[wire])
        }
        Kr::Dbfi => Reply::json(&json!({
            "rsp_cd": "00000",
            "Out1": [{
                "OrdNo": order, "OrgOrdNo": 0, "IsuNo": coded, "OrdQty": row.qty,
                "AllExecQty": row.filled, "MrcAbleQty": row.open, "BnsTpCode": "2",
                "OrdTrxPtnCode": 0
            }]
        }))
        .with_headers("cont_yn: N\r\n"),
        Kr::Toss => Reply::json(&json!({"result": {"hasNext": false, "orders": [{
            "orderId": order, "symbol": symbol, "side": "BUY", "quantity": qty,
            "execution": {"filledQuantity": filled, "remainingQuantity": open},
            "status": "PARTIAL_FILLED"
        }]}})),
    }
}

/// Verified `[qty, filled, cancelled, open]`, or the reason the broker answer was refused.
pub type Outcome = Result<[String; 4], String>;

/// Reconciles one accepted 005930 buy of 5 shares.
pub fn reconcile(env: &Env, venue: Kr, book: &PgFaithfulTestLedger) -> TestResult<Outcome> {
    let key = intent("005930", OrderSide::Buy, 1);
    let (id, symbol) = (order_id(venue).to_owned(), "005930");
    let (rt, broker, sc, clk, dl) = (&env.rt, &env.broker, &env.kr, &env.clock, deadline()?);
    let observed = match venue {
        Kr::Kis => {
            let query = KisDailyOrderQuery::all_for_date(TODAY);
            let report = rt.block_on(broker.kis_daily_orders_reconcile(sc, &query, clk, dl))?;
            let report = match report {
                Observed::Known(report) => report,
                Observed::Unknown { reason } => return Ok(Err(reason)),
            };
            return Ok(report
                .orders
                .iter()
                .find(|o| {
                    o.order_id == id && o.symbol == symbol && o.status != KisOrderStatus::Unknown
                })
                .map(|o| {
                    let [filled, open] = [o.filled_qty.value(), o.remaining_qty.value()];
                    ["5".to_owned(), filled, "0".to_owned(), open]
                })
                .ok_or_else(|| "no usable row".to_owned()));
        }
        Kr::Nh => {
            let price = Price::parse("70000", Currency::new("KRW")?)?;
            let qty = Qty::parse("5")?;
            let target = NhReconcileTarget::kr(key, id, symbol, OrderSide::Buy, qty, price)
                .with_trade_date(TODAY);
            rt.block_on(broker.nh_reconcile_order(sc, &target, book, clk, dl))?
        }
        Kr::Kiwoom => {
            let target = KiwoomReconcileTarget::new(key, id, symbol);
            rt.block_on(broker.kiwoom_reconcile_order(sc, &target, book, clk, dl))?
        }
        Kr::Ls => {
            let target = LsReconcileTarget::new(key, id, symbol);
            rt.block_on(broker.ls_reconcile_order(sc, &target, book, clk, dl))?
        }
        Kr::Kb => {
            let target = KbReconcileTarget {
                intent_key: key,
                order_id: id,
                symbol: symbol.to_owned(),
            };
            rt.block_on(broker.kb_reconcile_order(sc, &target, book, clk, dl))?
        }
        Kr::Meritz => {
            let target = MeritzReconcileTarget::new(key, id, symbol);
            rt.block_on(broker.meritz_reconcile_order(sc, &target, book, clk, dl))?
        }
        Kr::Dbfi => {
            let target = DbfiReconcileTarget::new(key, id, symbol);
            rt.block_on(broker.dbfi_reconcile_order(sc, &target, book, clk, dl))?
        }
        Kr::Toss => {
            let target = TossReconcileTarget::new(key, symbol).with_order_id(id);
            rt.block_on(broker.toss_reconcile_order(sc, &target, book, clk, dl))?
        }
    };
    Ok(match observed {
        Observed::Known(snapshot) => Ok(quantities(&snapshot)),
        Observed::Unknown { reason } => Err(reason),
    })
}

fn run(venue: Kr, row: &Row) -> TestResult<Outcome> {
    let env = Env::new(venue, vec![page(venue, row)])?;
    let book = ledger()?;
    let key = intent("005930", OrderSide::Buy, 1);
    book.seed_accepted(&key, order_id(venue), "5", "KRW", instant(NOW_SECS)?)?;
    let result = reconcile(&env, venue, &book)?;
    if result.is_err() {
        assert_not_saved(&book, &key)?;
    }
    assert_eq!(env.finish()?.len(), 1, "{venue:?} request count");
    Ok(result)
}

fn wire_order(venue: Kr) -> &'static str {
    if venue == Kr::Nh {
        "0008901"
    } else {
        order_id(venue)
    }
}

pub fn row(venue: Kr, [qty, filled, open]: [Value; 3]) -> Row {
    Row {
        symbol: "005930",
        order: wire_order(venue),
        qty,
        filled,
        open,
    }
}

#[test]
fn a_conserving_row_is_accepted_by_every_broker() -> TestResult {
    for venue in KR_BROKERS {
        let got = run(venue, &row(venue, [json!(5), json!(2), json!(3)]))?;
        let want = ["5", "2", "0", "3"].map(str::to_owned);
        assert_eq!(got, Ok(want), "{venue:?}");
    }
    Ok(())
}

#[test]
fn overfill_and_broken_conservation_are_refused_and_never_saved() -> TestResult {
    for venue in KR_BROKERS {
        for bad in [[5, 6, 0], [5, 5, 5], [5, 2, 4], [0, 0, 0]] {
            let got = run(venue, &row(venue, bad.map(|n| json!(n))))?;
            assert!(got.is_err(), "{venue:?} accepted {bad:?}");
        }
    }
    Ok(())
}

#[test]
fn inexact_quantities_are_refused_by_every_broker() -> TestResult {
    let bad = [
        json!("-1"),
        json!("NaN"),
        json!("2.5"),
        json!("2e1"),
        json!("1,000"),
        json!(".5"),
        json!("99999999999999999999999999999999"),
        json!(""),
    ];
    for venue in KR_BROKERS {
        for value in &bad {
            let got = run(venue, &row(venue, [json!(5), value.clone(), json!(3)]))?;
            assert!(got.is_err(), "{venue:?} accepted filled={value}");
        }
    }
    Ok(())
}

#[test]
fn another_order_or_symbol_never_satisfies_the_target() -> TestResult {
    for venue in KR_BROKERS {
        let mut other_order = row(venue, [json!(5), json!(2), json!(3)]);
        other_order.order = "0008902";
        assert!(run(venue, &other_order)?.is_err(), "{venue:?} order");
        let mut other_symbol = row(venue, [json!(5), json!(2), json!(3)]);
        other_symbol.symbol = "000660";
        assert!(run(venue, &other_symbol)?.is_err(), "{venue:?} symbol");
    }
    Ok(())
}
