use qb_types::{Currency, Observed, Price, Qty};
use quantus_connector::{
    Broker, BrokerConfig, KiwoomNewOrderRequest, KiwoomOrderClient, KiwoomOrderLifecycleStatus,
    KiwoomOrderLookup, KiwoomOrderType, KiwoomReconcileTarget, KiwoomUsVenue, Market, OrderSide,
    ReconcileStatus,
};
use serde_json::{json, Value};

use crate::{
    kt00007_row,
    ledger::{intent, make_guard, order_approval, policy, ReconcileLedger},
    server::{
        config, deadline, fixed_clock, json_reply, runtime, scope, MockReply,
        ReconcileLoopbackServer, TestResult,
    },
    Kt00007Spec,
};

fn mk_cncl(ord_no: &str, ord_qty: &str, mdfy_cncl: &str, cnfm_qty: Option<&str>) -> Value {
    kt00007_row(Kt00007Spec {
        ord_no,
        ori_ord: "0000050",
        ord_qty,
        cntr_qty: "0",
        ord_remnq: "0",
        mdfy_cncl,
        cnfm_qty,
    })
}

fn kr_fault_replies() -> Result<Vec<MockReply>, Box<dyn std::error::Error>> {
    let orig = kt00007_row(Kt00007Spec {
        ord_no: "0000050",
        ori_ord: "0000000",
        ord_qty: "3",
        cntr_qty: "1",
        ord_remnq: "0",
        mdfy_cncl: "",
        cnfm_qty: None,
    });
    let filled = kt00007_row(Kt00007Spec {
        ord_no: "0000050",
        ori_ord: "0000000",
        ord_qty: "3",
        cntr_qty: "3",
        ord_remnq: "0",
        mdfy_cncl: "",
        cnfm_qty: Some("0"),
    });
    let no_cnfm = mk_cncl("0000051", "2", "취소", None);
    let with_cnfm = mk_cncl("0000052", "9", "취소확인", Some("1"));
    let partial_no_cnfm = mk_cncl("0000053", "1", "취소확인", None);
    let dup_cncl = mk_cncl("0000051", "1", "취소확인", Some("1"));
    let late_amend = mk_cncl("0000054", "1", "정정확인", Some("1"));
    let wrap = |rows: Value| {
        json_reply(
            200,
            &json!({"return_code": 0, "acnt_ord_cntr_prps_dtl": rows}),
            "cont-yn: N\r\n",
        )
    };
    Ok(vec![
        json_reply(200, &json!({"return_code": 0, "ord_no": "0000050"}), "")?,
        wrap(json!([&orig, &with_cnfm, &partial_no_cnfm]))?,
        wrap(json!([&orig, &dup_cncl, &dup_cncl]))?,
        wrap(json!([&orig, &no_cnfm]))?,
        wrap(json!([&filled, &late_amend]))?,
    ])
}

#[test]
fn kr_kt00007_cancel_cnfm_qty_modes_conservation_faults_and_save_failure() -> TestResult {
    let server = ReconcileLoopbackServer::start(kr_fault_replies()?)?;
    let client = KiwoomOrderClient::new(config(&server.origin))?;
    let broker = Broker::read_only(BrokerConfig::new().with_kiwoom(config(&server.origin)))?;
    let ledger = ReconcileLedger::new();
    let rt = runtime()?;
    let (clock, now) = fixed_clock()?;
    let sc = scope("acct-kiwoom-kr-02", Market::Kr);
    let key = intent("acct-kiwoom-kr-02", "005930", 1);
    let pol = policy("acct-kiwoom-kr-02", Market::Kr, "500000")?;
    let req = KiwoomNewOrderRequest {
        symbol: "005930".to_owned(),
        side: OrderSide::Buy,
        order_type: KiwoomOrderType::Limit,
        quantity: Qty::parse("3")?,
        price: Some(Price::parse("70000", Currency::new("KRW")?)?),
        us_venue: None,
    };
    let app = order_approval(&sc, &key, &req, now)?;
    drop(rt.block_on(client.submit_order(
        &make_guard(&pol, &app, &key, &sc),
        &req,
        &ledger,
        &clock,
        deadline()?,
    ))?);

    let target = KiwoomReconcileTarget::new(key.clone(), "0000050", "005930");
    let lkp = KiwoomOrderLookup::new("0000050", "005930");
    let Observed::Known(st_mixed) =
        rt.block_on(broker.kiwoom_order_status(&sc, &lkp, &clock, deadline()?))?
    else {
        return Err("expected order_status".into());
    };
    assert_eq!(st_mixed.status, KiwoomOrderLifecycleStatus::Unknown);

    assert_eq!(
        rt.block_on(broker.kiwoom_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?,
        Observed::Unknown {
            reason: "kiwoom_reconcile_order_status_unknown".to_owned()
        }
    );
    assert_eq!(ledger.snapshot(&key).and_then(|r| r.reconciled), None);

    ledger.inject_next_save_failure("save_io_err");
    assert_eq!(
        rt.block_on(broker.kiwoom_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?,
        Observed::Unknown {
            reason: "kiwoom_reconcile_ledger_save_failed:save_io_err".to_owned()
        }
    );

    let Observed::Known(snap_filled) =
        rt.block_on(broker.kiwoom_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?
    else {
        return Err("expected filled snapshot".into());
    };
    assert_eq!(
        (snap_filled.status, snap_filled.cumulative_filled),
        (ReconcileStatus::Closed, Qty::parse("3")?)
    );
    assert_eq!(server.finish()?.len(), 5);
    Ok(())
}

fn us_ust21150_row(cntr: &str, rem: &str, cncl: &str) -> Value {
    json!({
        "ord_no": "000000282", "stk_cd": "NVDA", "crnc_code": "USD",
        "slby_tp": "2", "frgn_trde_tp": "00", "ord_qty": "5",
        "cntr_qty": cntr, "ord_remnq": rem, "mdfy_qty": "0",
        "cncl_qty": cncl, "ord_uv": "200.0000", "cntr_uv": "199.7700"
    })
}

#[test]
fn us_ust21150_reconcile_rejects_mdfy_cncl_and_closes_when_conserved() -> TestResult {
    let server = ReconcileLoopbackServer::start(vec![
        json_reply(200, &json!({"return_code": 0, "ord_no": "000000282"}), "")?,
        json_reply(
            200,
            &json!({"return_code": 0, "result_list": [us_ust21150_row("0", "0", "5")]}),
            "cont-yn: N\r\n",
        )?,
        json_reply(
            200,
            &json!({"return_code": 0, "result_list": [us_ust21150_row("2", "4", "0")]}),
            "cont-yn: N\r\n",
        )?,
        json_reply(
            200,
            &json!({"return_code": 0, "result_list": [us_ust21150_row("5", "0", "0")]}),
            "cont-yn: N\r\n",
        )?,
    ])?;
    let client = KiwoomOrderClient::new(config(&server.origin))?;
    let broker = Broker::read_only(BrokerConfig::new().with_kiwoom(config(&server.origin)))?;
    let ledger = ReconcileLedger::new();
    let rt = runtime()?;
    let (clock, now) = fixed_clock()?;
    let sc = scope("acct-kiwoom-us-01", Market::Us);
    let key = intent("acct-kiwoom-us-01", "NVDA", 1);
    let pol = policy("acct-kiwoom-us-01", Market::Us, "5000")?;
    let req = KiwoomNewOrderRequest {
        symbol: "NVDA".to_owned(),
        side: OrderSide::Buy,
        order_type: KiwoomOrderType::Limit,
        quantity: Qty::parse("5")?,
        price: Some(Price::parse("200", Currency::new("USD")?)?),
        us_venue: Some(KiwoomUsVenue::Nasdaq),
    };
    let app = order_approval(&sc, &key, &req, now)?;
    drop(rt.block_on(client.submit_order(
        &make_guard(&pol, &app, &key, &sc),
        &req,
        &ledger,
        &clock,
        deadline()?,
    ))?);

    let target = KiwoomReconcileTarget::new(key.clone(), "000000282", "NVDA")
        .with_us_venue(KiwoomUsVenue::Nasdaq);
    assert_eq!(
        rt.block_on(broker.kiwoom_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?,
        Observed::Unknown {
            reason: "kiwoom_reconcile_order_status_unknown".to_owned()
        }
    );
    assert_eq!(
        rt.block_on(broker.kiwoom_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?,
        Observed::Unknown {
            reason: "kiwoom_reconcile_order_status_unknown".to_owned()
        }
    );
    assert_eq!(
        rt.block_on(broker.kiwoom_reconcile_order(
            &scope("acct-other", Market::Us),
            &target,
            &ledger,
            &clock,
            deadline()?
        ))?,
        Observed::Unknown {
            reason: "kiwoom_reconcile_account_mismatch".to_owned()
        }
    );
    assert_eq!(ledger.snapshot(&key).and_then(|r| r.reconciled), None);

    let Observed::Known(snap) =
        rt.block_on(broker.kiwoom_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?
    else {
        return Err("expected US closed snapshot".into());
    };
    assert_eq!(snap.status, ReconcileStatus::Closed);
    assert_eq!(snap.cumulative_filled, Qty::parse("5")?);
    assert_eq!(ledger.snapshot(&key).and_then(|r| r.reconciled), Some(snap));
    assert_eq!(server.finish()?.len(), 4);
    Ok(())
}
