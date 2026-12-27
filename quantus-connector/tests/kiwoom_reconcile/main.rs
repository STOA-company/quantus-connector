mod fault_and_us_tests;
mod ledger;
mod server;

use qb_types::{Currency, Observed, Price, Qty};
use quantus_connector::{
    Broker, BrokerConfig, KiwoomNewOrderRequest, KiwoomOrderClient, KiwoomOrderDispatchOutcome,
    KiwoomOrderSubmitOutcome, KiwoomOrderType, KiwoomReconcileTarget, LedgerState, Market,
    OrderSide, ReadOnly, ReconcileStatus,
};
use serde_json::{json, Value};

use crate::{
    ledger::{intent, make_guard, order_approval, policy, ReconcileLedger},
    server::{
        config, deadline, fixed_clock, json_reply, runtime, scope, MockReply,
        ReconcileLoopbackServer, TestResult,
    },
};

pub(crate) struct Kt00007Spec<'a> {
    pub(crate) ord_no: &'a str,
    pub(crate) ori_ord: &'a str,
    pub(crate) ord_qty: &'a str,
    pub(crate) cntr_qty: &'a str,
    pub(crate) ord_remnq: &'a str,
    pub(crate) mdfy_cncl: &'a str,
    pub(crate) cnfm_qty: Option<&'a str>,
}

pub(crate) fn kt00007_row(spec: Kt00007Spec<'_>) -> Value {
    let mut obj = json!({
        "ord_no": spec.ord_no, "stk_cd": "A005930", "trde_tp": "보통",
        "ord_qty": spec.ord_qty, "ord_uv": "0000070000", "ori_ord": spec.ori_ord,
        "stk_nm": "삼성전자", "io_tp_nm": "현금매수",
        "cntr_qty": spec.cntr_qty, "cntr_uv": "0000070000",
        "ord_remnq": spec.ord_remnq, "mdfy_cncl": spec.mdfy_cncl, "dmst_stex_tp": "KRX"
    });
    if let (Some(map), Some(cnfm)) = (obj.as_object_mut(), spec.cnfm_qty) {
        map.insert("cnfm_qty".to_owned(), json!(cnfm));
    }
    obj
}

fn enqueue_e2e_kt00007_pages(server: &ReconcileLoopbackServer) -> TestResult {
    let other = kt00007_row(Kt00007Spec {
        ord_no: "0000049",
        ori_ord: "0000000",
        ord_qty: "1",
        cntr_qty: "1",
        ord_remnq: "0",
        mdfy_cncl: "",
        cnfm_qty: Some("0"),
    });
    let partial = kt00007_row(Kt00007Spec {
        ord_no: "0000050",
        ori_ord: "0000000",
        ord_qty: "+000000003",
        cntr_qty: "+000000001",
        ord_remnq: "+000000002",
        mdfy_cncl: "",
        cnfm_qty: Some("0"),
    });
    let closed_orig = kt00007_row(Kt00007Spec {
        ord_no: "0000050",
        ori_ord: "0000000",
        ord_qty: "3",
        cntr_qty: "1",
        ord_remnq: "0",
        mdfy_cncl: "",
        cnfm_qty: Some("0"),
    });
    let cancel_row = kt00007_row(Kt00007Spec {
        ord_no: "0000051",
        ori_ord: "0000050",
        ord_qty: "99",
        cntr_qty: "0",
        ord_remnq: "0",
        mdfy_cncl: "취소확인",
        cnfm_qty: Some("+000000002"),
    });
    server.enqueue(vec![
        json_reply(
            200,
            &json!({"return_code": 0, "acnt_ord_cntr_prps_dtl": [other]}),
            "cont-yn: Y\r\nnext-key: K1\r\n",
        )?,
        json_reply(
            200,
            &json!({"return_code": 0, "acnt_ord_cntr_prps_dtl": [partial]}),
            "cont-yn: N\r\n",
        )?,
        json_reply(
            200,
            &json!({"return_code": 0, "acnt_ord_cntr_prps_dtl": [closed_orig, cancel_row]}),
            "cont-yn: N\r\n",
        )?,
    ])
}

#[test]
fn e2e_kr_tcp_drop_retry_and_multipage_kt00007_reconcile_with_linked_cancel() -> TestResult {
    let server = ReconcileLoopbackServer::start(vec![MockReply::DropTcp])?;
    let client = KiwoomOrderClient::new(config(&server.origin))?;
    let broker: Broker<ReadOnly> =
        Broker::read_only(BrokerConfig::new().with_kiwoom(config(&server.origin)))?;
    let ledger = ReconcileLedger::new();
    let rt = runtime()?;
    let (clock, now) = fixed_clock()?;
    let sc = scope("acct-kiwoom-kr-01", Market::Kr);
    let key = intent("acct-kiwoom-kr-01", "005930", 1);
    let pol = policy("acct-kiwoom-kr-01", Market::Kr, "500000")?;
    let req = KiwoomNewOrderRequest {
        symbol: "005930".to_owned(),
        side: OrderSide::Buy,
        order_type: KiwoomOrderType::Limit,
        quantity: Qty::parse("3")?,
        price: Some(Price::parse("70000", Currency::new("KRW")?)?),
        us_venue: None,
    };
    let app = order_approval(&sc, &key, &req, now)?;
    let g = make_guard(&pol, &app, &key, &sc);

    let first = rt.block_on(client.submit_order(&g, &req, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        first,
        KiwoomOrderSubmitOutcome::Dispatched {
            outcome: KiwoomOrderDispatchOutcome::Unknown { .. },
            record: Some(ref rec),
            ..
        } if matches!(rec.state, LedgerState::Unknown { .. })
    ));
    let retry = rt.block_on(client.submit_order(&g, &req, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        retry,
        KiwoomOrderSubmitOutcome::AlreadyRecorded { .. }
    ));

    enqueue_e2e_kt00007_pages(&server)?;
    let target = KiwoomReconcileTarget::new(key.clone(), "0000050", "005930");
    let Observed::Known(snap1) =
        rt.block_on(broker.kiwoom_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?
    else {
        return Err("expected pass1".into());
    };
    assert_eq!(
        (snap1.pages_fetched, snap1.status),
        (2, ReconcileStatus::Open)
    );
    assert_eq!(
        (snap1.cumulative_filled, snap1.open_remaining),
        (Qty::parse("1")?, Qty::parse("2")?)
    );

    let Observed::Known(snap2) =
        rt.block_on(broker.kiwoom_reconcile_order(&sc, &target, &ledger, &clock, deadline()?))?
    else {
        return Err("expected pass2".into());
    };
    assert_eq!(snap2.status, ReconcileStatus::Closed);
    assert_eq!(snap2.confirmed_cancelled, Qty::parse("2")?);
    assert_eq!(
        snap2.cancels.get("0000051").map(|c| &c.qty),
        Some(&Qty::parse("2")?)
    );
    assert_eq!(
        ledger.snapshot(&key).and_then(|r| r.reconciled),
        Some(snap2)
    );

    let seen = server.finish()?;
    assert_eq!(
        seen.iter().filter(|r| r.path == "/api/dostk/ordr").count(),
        1
    );
    let kt_call = seen.get(1).ok_or("missing kt00007")?;
    assert_eq!(kt_call.header("api-id"), Some("kt00007"));
    let body: Value = serde_json::from_slice(&kt_call.body)?;
    assert_eq!(body.get("ord_dt").and_then(Value::as_str), Some("20260927"));
    Ok(())
}
