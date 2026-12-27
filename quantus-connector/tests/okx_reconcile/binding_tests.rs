use qb_types::{Observed, Qty};
use quantus_connector::{
    Broker, BrokerConfig, IntentKey, Mode, OkxBrokerCode, OkxConfig, OkxOrderClient,
    OkxReconcileTarget, OkxWriteGuard, OrderSide, ReconcileStatus, Scope,
};

use crate::{
    ledger::{
        deadline, fixed_clock, okx_intent, okx_order_approval, okx_policy, runtime,
        ReconcileLedger, TestResult,
    },
    server::{json_ok, MockOkxReconcileServer, TEST_BROKER_CODE},
    tests::{api_auth, fill_item, order_json, swap_limit_req, swap_scope},
};

pub fn seed_accepted(
    rt: &tokio::runtime::Runtime,
    origin: &str,
    ledger: &ReconcileLedger,
    scope: &Scope,
    leg_seq: u32,
    cl_id: &str,
) -> Result<IntentKey, Box<dyn std::error::Error>> {
    let client = OkxOrderClient::new(
        OkxConfig::new(origin, api_auth())
            .with_broker_code(OkxBrokerCode::parse(TEST_BROKER_CODE)?),
    )?;
    let clock = fixed_clock()?;
    let req = swap_limit_req("BTC-USDT-SWAP", "5", "50000", Some(cl_id))?;
    let key = okx_intent(&scope.account_ref, "BTC-USDT-SWAP", OrderSide::Buy, leg_seq);
    let policy = okx_policy(scope, "500000", 1)?;
    let app = okx_order_approval(scope, &key, &req, 1)?;
    let guard = OkxWriteGuard {
        policy: &policy,
        approval: &app,
        intent_key: &key,
        scope,
    };
    drop(rt.block_on(client.submit_order(&guard, &req, None, ledger, &clock, deadline()?))?);
    Ok(key)
}

#[test]
fn with_ord_id_rejects_empty_missing_mismatched_cl_ord_id_and_wrong_inst_id_as_unknown(
) -> TestResult {
    let missing_cl_ord = r#"{"code":"0","msg":"","data":[{"ordId":"ord-bind-1","instId":"BTC-USDT-SWAP","state":"filled","sz":"5","accFillSz":"5","avgPx":"50000"}]}"#;
    let fill_full = fill_item(
        "BTC-USDT-SWAP",
        "ord-bind-1",
        "clbind1",
        "tr-b1",
        "bl-b1",
        "5",
        "50000",
    );
    let server = MockOkxReconcileServer::start(vec![
        json_ok(
            r#"{"code":"0","msg":"","data":[{"ordId":"ord-bind-1","clOrdId":"clbind1","sCode":"0","sMsg":""}]}"#,
        ),
        json_ok(order_json(
            "ord-bind-1",
            "",
            "BTC-USDT-SWAP",
            "filled",
            "5",
            "5",
            "50000",
        )),
        json_ok(missing_cl_ord),
        json_ok(order_json(
            "ord-bind-1",
            "other-cl-id",
            "BTC-USDT-SWAP",
            "filled",
            "5",
            "5",
            "50000",
        )),
        json_ok(order_json(
            "ord-bind-1",
            "clbind1",
            "BTC-USDT-SWAP",
            "filled",
            "5",
            "5",
            "50000",
        )),
        json_ok(format!(r#"{{"code":"0","msg":"","data":[{fill_full}]}}"#)),
        json_ok(r#"{"code":"0","msg":"","data":[]}"#),
    ])?;
    let broker = Broker::read_only(
        BrokerConfig::new().with_okx(OkxConfig::new(&server.origin, api_auth())),
    )?;
    let ledger = ReconcileLedger::new();
    let clock = fixed_clock()?;
    let rt = runtime()?;
    let scope = swap_scope("acct-bind-01", Mode::Demo);
    let key = seed_accepted(&rt, &server.origin, &ledger, &scope, 50, "clbind1")?;

    // 1) target.inst_id != intent_key.instrument_id -> Unknown with 0 HTTP calls!
    let wrong_inst =
        OkxReconcileTarget::new(key.clone(), "ETH-USDT-SWAP").with_ord_id("ord-bind-1");
    assert_eq!(
        rt.block_on(broker.okx_reconcile_order(&scope, &wrong_inst, &ledger, &clock, deadline()?))?,
        Observed::Unknown {
            reason: "okx_reconcile_inst_id_mismatch".to_owned()
        }
    );

    // 2) with_ord_id where exchange returns empty, omitted, or mismatched clOrdId -> Unknown (0 fills GETs).
    let target = OkxReconcileTarget::new(key.clone(), "BTC-USDT-SWAP").with_ord_id("ord-bind-1");
    for _ in 0..3 {
        assert_eq!(
            rt.block_on(broker.okx_reconcile_order(&scope, &target, &ledger, &clock, deadline()?))?,
            Observed::Unknown {
                reason: "okx_reconcile_cl_ord_id_mismatch".to_owned()
            }
        );
    }
    assert!(ledger.snapshot(&key).and_then(|r| r.reconciled).is_none());

    // 3) Matching inst_id + matching clOrdId via with_ord_id succeeds cleanly.
    let Observed::Known(snap) =
        rt.block_on(broker.okx_reconcile_order(&scope, &target, &ledger, &clock, deadline()?))?
    else {
        return Err("expected Known reconciled snapshot".into());
    };
    assert_eq!(snap.cumulative_filled, Qty::parse("5")?);
    assert_eq!(snap.status, ReconcileStatus::Closed);
    // 1 POST + 3 rejected order GETs (0 fills) + 1 valid order GET + 2 fills pages = 7 requests.
    assert_eq!(server.finish()?.len(), 7);
    Ok(())
}
