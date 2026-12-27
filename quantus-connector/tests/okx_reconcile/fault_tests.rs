use qb_types::{Currency, Observed, Price, Qty};
use quantus_connector::{
    Broker, BrokerConfig, IntentKey, Mode, OkxBrokerCode, OkxConfig, OkxExchangeOrderState,
    OkxOrderClient, OkxOrderLookup, OkxReconcileTarget, OkxWriteGuard, OrderSide, ReadOnly,
    ReconcileStatus, Scope,
};

use crate::{
    ledger::{
        deadline, fixed_clock, okx_intent, okx_order_approval, okx_policy, runtime,
        ReconcileLedger, TestResult,
    },
    server::{json_ok, MockOkxReconcileServer, MockReply, TEST_BROKER_CODE},
    tests::{api_auth, fill_item, order_json, swap_limit_req, swap_scope},
};

fn seed_accepted_order(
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
fn okx_order_status_fail_closed_on_empty_overfill_negative_error_and_drop() -> TestResult {
    let server = MockOkxReconcileServer::start(vec![
        json_ok(r#"{"code":"0","msg":"","data":[]}"#),
        json_ok(order_json(
            "o1",
            "cl1",
            "BTC-USDT-SWAP",
            "live",
            "5",
            "6",
            "",
        )),
        json_ok(order_json(
            "o1",
            "cl1",
            "BTC-USDT-SWAP",
            "live",
            "-1",
            "0",
            "",
        )),
        json_ok(r#"{"code":"50111","msg":"bad key","data":[]}"#),
        MockReply::DropTcp,
        json_ok(order_json(
            "ord-ok",
            "clok1",
            "BTC-USDT-SWAP",
            "filled",
            "2",
            "2",
            "50123.5",
        )),
    ])?;
    let broker: Broker<ReadOnly> = Broker::read_only(
        BrokerConfig::new().with_okx(OkxConfig::new(&server.origin, api_auth())),
    )?;
    let clock = fixed_clock()?;
    let rt = runtime()?;
    let scope = swap_scope("acct-fault", Mode::Demo);
    let lkp = OkxOrderLookup::by_cl_ord_id("BTC-USDT-SWAP", "cl1");

    for expected in [
        "okx_order_not_found",
        "okx_order_acc_fill_exceeds_sz",
        "okx_order_non_positive_sz",
        "okx_error_50111",
        "http_transport_error",
    ] {
        let obs = rt.block_on(broker.okx_order_status(&scope, &lkp, &clock, deadline()?))?;
        assert_eq!(
            obs,
            Observed::Unknown {
                reason: expected.to_owned()
            }
        );
    }
    let ok_lkp = OkxOrderLookup::by_cl_ord_id("BTC-USDT-SWAP", "clok1");
    let Observed::Known(snap) =
        rt.block_on(broker.okx_order_status(&scope, &ok_lkp, &clock, deadline()?))?
    else {
        return Err("expected Known status".into());
    };
    assert_eq!(snap.state, OkxExchangeOrderState::Filled);
    assert_eq!(
        snap.avg_px,
        Some(Price::parse("50123.5", Currency::new("USDT")?)?)
    );
    assert_eq!(server.finish()?.len(), 6);
    Ok(())
}

#[test]
fn okx_reconcile_rejects_exceeding_intent_fill_mismatch_and_account_mismatch() -> TestResult {
    let fill_half = fill_item(
        "BTC-USDT-SWAP",
        "ord-rec-2",
        "clrec2",
        "tr-1",
        "bl-1",
        "1",
        "50000",
    );
    let server = MockOkxReconcileServer::start(vec![
        json_ok(
            r#"{"code":"0","msg":"","data":[{"ordId":"ord-rec-2","clOrdId":"clrec2","sCode":"0","sMsg":""}]}"#,
        ),
        json_ok(order_json(
            "ord-rec-2",
            "clrec2",
            "BTC-USDT-SWAP",
            "live",
            "6",
            "0",
            "",
        )),
        json_ok(order_json(
            "ord-rec-2",
            "clrec2",
            "BTC-USDT-SWAP",
            "partially_filled",
            "5",
            "2",
            "50000",
        )),
        json_ok(format!(r#"{{"code":"0","msg":"","data":[{fill_half}]}}"#)),
        json_ok(r#"{"code":"0","msg":"","data":[]}"#),
    ])?;
    let broker: Broker<ReadOnly> = Broker::read_only(
        BrokerConfig::new().with_okx(OkxConfig::new(&server.origin, api_auth())),
    )?;
    let ledger = ReconcileLedger::new();
    let clock = fixed_clock()?;
    let rt = runtime()?;
    let scope = swap_scope("acct-fault", Mode::Demo);
    let key = seed_accepted_order(&rt, &server.origin, &ledger, &scope, 2, "clrec2")?;
    let target = OkxReconcileTarget::new(key, "BTC-USDT-SWAP");

    assert_eq!(
        rt.block_on(broker.okx_reconcile_order(
            &swap_scope("acct-other", Mode::Demo),
            &target,
            &ledger,
            &clock,
            deadline()?,
        ))?,
        Observed::Unknown {
            reason: "okx_reconcile_account_mismatch".to_owned()
        }
    );
    let missing = OkxReconcileTarget::new(
        okx_intent(&scope.account_ref, "BTC-USDT-SWAP", OrderSide::Buy, 99),
        "BTC-USDT-SWAP",
    );
    assert_eq!(
        rt.block_on(broker.okx_reconcile_order(&scope, &missing, &ledger, &clock, deadline()?))?,
        Observed::Unknown {
            reason: "okx_reconcile_intent_not_in_ledger".to_owned()
        }
    );
    assert_eq!(
        rt.block_on(broker.okx_reconcile_order(&scope, &target, &ledger, &clock, deadline()?))?,
        Observed::Unknown {
            reason: "okx_reconcile_accepted_qty_exceeds_intent".to_owned()
        }
    );
    assert_eq!(
        rt.block_on(broker.okx_reconcile_order(&scope, &target, &ledger, &clock, deadline()?))?,
        Observed::Unknown {
            reason: "okx_reconcile_fills_mismatch_acc_fill".to_owned()
        }
    );
    assert_eq!(server.finish()?.len(), 5);
    Ok(())
}

#[test]
fn okx_reconcile_handles_save_failure_and_mmp_canceled_by_ord_id() -> TestResult {
    let fill_one = fill_item(
        "BTC-USDT-SWAP",
        "ord-rec-3",
        "clrec3",
        "tr-1",
        "bl-1",
        "1",
        "50000",
    );
    let fill_full = fill_item(
        "BTC-USDT-SWAP",
        "ord-rec-3",
        "clrec3",
        "tr-2",
        "bl-2",
        "5",
        "50000",
    );
    let server = MockOkxReconcileServer::start(vec![
        json_ok(
            r#"{"code":"0","msg":"","data":[{"ordId":"ord-rec-3","clOrdId":"clrec3","sCode":"0","sMsg":""}]}"#,
        ),
        json_ok(order_json(
            "ord-rec-3",
            "clrec3",
            "BTC-USDT-SWAP",
            "filled",
            "5",
            "5",
            "50000",
        )),
        json_ok(format!(r#"{{"code":"0","msg":"","data":[{fill_full}]}}"#)),
        json_ok(r#"{"code":"0","msg":"","data":[]}"#),
        json_ok(order_json(
            "ord-rec-3",
            "clrec3",
            "BTC-USDT-SWAP",
            "mmp_canceled",
            "5",
            "1",
            "50000",
        )),
        json_ok(format!(r#"{{"code":"0","msg":"","data":[{fill_one}]}}"#)),
        json_ok(r#"{"code":"0","msg":"","data":[]}"#),
    ])?;
    let broker: Broker<ReadOnly> = Broker::read_only(
        BrokerConfig::new().with_okx(OkxConfig::new(&server.origin, api_auth())),
    )?;
    let ledger = ReconcileLedger::new();
    let clock = fixed_clock()?;
    let rt = runtime()?;
    let scope = swap_scope("acct-fault", Mode::Demo);
    let key = seed_accepted_order(&rt, &server.origin, &ledger, &scope, 3, "clrec3")?;
    let target = OkxReconcileTarget::new(key.clone(), "BTC-USDT-SWAP");

    ledger.inject_next_save_reconcile_failure("db_write_timeout");
    assert_eq!(
        rt.block_on(broker.okx_reconcile_order(&scope, &target, &ledger, &clock, deadline()?))?,
        Observed::Unknown {
            reason: "okx_reconcile_ledger_save_failed:db_write_timeout".to_owned()
        }
    );
    assert!(ledger.snapshot(&key).and_then(|r| r.reconciled).is_none());

    let ord_target = target.with_ord_id("ord-rec-3");
    let Observed::Known(mmp_snap) =
        rt.block_on(broker.okx_reconcile_order(&scope, &ord_target, &ledger, &clock, deadline()?))?
    else {
        return Err("expected Known mmp_canceled snapshot".into());
    };
    assert_eq!(mmp_snap.cumulative_filled, Qty::parse("1")?);
    assert_eq!(mmp_snap.confirmed_cancelled, Qty::parse("4")?);
    assert_eq!(mmp_snap.open_remaining, Qty::parse("0")?);
    assert_eq!(mmp_snap.status, ReconcileStatus::Closed);
    assert_eq!(server.finish()?.len(), 7);
    Ok(())
}

fn live_filled_dup_replies() -> Vec<MockReply> {
    let f_a = fill_item(
        "BTC-USDT-SWAP",
        "ord-rec-4",
        "clrec4",
        "tr-dup",
        "bl-1",
        "2",
        "50000",
    );
    let f_b = fill_item(
        "BTC-USDT-SWAP",
        "ord-rec-4",
        "clrec4",
        "tr-dup",
        "bl-2",
        "3",
        "50000",
    );
    let f_full = fill_item(
        "BTC-USDT-SWAP",
        "ord-rec-4",
        "clrec4",
        "tr-ok",
        "bl-3",
        "5",
        "50000",
    );
    vec![
        json_ok(
            r#"{"code":"0","msg":"","data":[{"ordId":"ord-rec-4","clOrdId":"clrec4","sCode":"0","sMsg":""}]}"#,
        ),
        json_ok(order_json(
            "ord-rec-4",
            "clrec4",
            "BTC-USDT-SWAP",
            "live",
            "5",
            "0",
            "",
        )),
        json_ok(r#"{"code":"0","msg":"","data":[]}"#),
        json_ok(order_json(
            "ord-rec-4",
            "clrec4",
            "BTC-USDT-SWAP",
            "filled",
            "5",
            "5",
            "50000",
        )),
        json_ok(format!(r#"{{"code":"0","msg":"","data":[{f_a},{f_b}]}}"#)),
        json_ok(r#"{"code":"0","msg":"","data":[]}"#),
        json_ok(order_json(
            "ord-rec-4",
            "clrec4",
            "BTC-USDT-SWAP",
            "filled",
            "5",
            "5",
            "50000",
        )),
        json_ok(format!(r#"{{"code":"0","msg":"","data":[{f_full}]}}"#)),
        json_ok(r#"{"code":"0","msg":"","data":[]}"#),
    ]
}

#[test]
fn okx_reconcile_covers_live_filled_and_conflicting_duplicate_trade_id() -> TestResult {
    let server = MockOkxReconcileServer::start(live_filled_dup_replies())?;
    let broker: Broker<ReadOnly> = Broker::read_only(
        BrokerConfig::new().with_okx(OkxConfig::new(&server.origin, api_auth())),
    )?;
    let ledger = ReconcileLedger::new();
    let clock = fixed_clock()?;
    let rt = runtime()?;
    let scope = swap_scope("acct-fault", Mode::Demo);
    let key = seed_accepted_order(&rt, &server.origin, &ledger, &scope, 4, "clrec4")?;
    let target = OkxReconcileTarget::new(key, "BTC-USDT-SWAP");

    let Observed::Known(live_snap) =
        rt.block_on(broker.okx_reconcile_order(&scope, &target, &ledger, &clock, deadline()?))?
    else {
        return Err("expected Known live snapshot".into());
    };
    assert_eq!(live_snap.cumulative_filled, Qty::parse("0")?);
    assert_eq!(live_snap.open_remaining, Qty::parse("5")?);
    assert_eq!(live_snap.status, ReconcileStatus::Open);

    assert_eq!(
        rt.block_on(broker.okx_reconcile_order(&scope, &target, &ledger, &clock, deadline()?))?,
        Observed::Unknown {
            reason: "okx_reconcile_conflicting_duplicate_fill".to_owned()
        }
    );

    let Observed::Known(filled_snap) =
        rt.block_on(broker.okx_reconcile_order(&scope, &target, &ledger, &clock, deadline()?))?
    else {
        return Err("expected Known filled snapshot".into());
    };
    assert_eq!(filled_snap.cumulative_filled, Qty::parse("5")?);
    assert_eq!(filled_snap.confirmed_cancelled, Qty::parse("0")?);
    assert_eq!(filled_snap.open_remaining, Qty::parse("0")?);
    assert_eq!(filled_snap.status, ReconcileStatus::Closed);
    assert_eq!(server.finish()?.len(), 9);
    Ok(())
}
