mod ledger;
mod server;

use qb_types::{Observed, Qty};
use quantus_connector::{Broker, BrokerConfig, DbfiReconcileTarget, Market, ReconcileStatus};
use serde_json::json;

use crate::{
    ledger::{intent_key, InMemoryReconcileLedger},
    server::{
        deadline, fixed_clock, json_reply, reconcile_config, runtime, scope,
        ReconcileLoopbackServer, TestResult,
    },
};

#[test]
fn dbfi_kr_reconcile_multipage_partial_fill_and_confirmed_cancel_conservation() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let server = ReconcileLoopbackServer::start(vec![
        json_reply(
            200,
            &json!({
                "rsp_cd": "00000",
                "Out1": [{
                    "OrdNo": 42, "OrgOrdNo": 0, "IsuNo": "A005930",
                    "OrdQty": 5, "AllExecQty": 2, "MrcAbleQty": 0, "MrcQty": 3,
                    "AvrExecPrc": "70000", "OrdTrxPtnCode": 0
                }]
            }),
            "cont_yn: Y\r\ncont_key: REC_P2\r\n",
        )?,
        json_reply(
            200,
            &json!({
                "rsp_cd": "00000",
                "Out1": [{
                    "OrdNo": 43, "OrgOrdNo": 42, "IsuNo": "A005930",
                    "OrdQty": 3, "AllExecQty": 0, "MrcAbleQty": 0, "OrdTrxPtnCode": 8
                }]
            }),
            "cont_yn: N\r\n",
        )?,
    ])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(reconcile_config(&server.origin, false)))?;
    let ledger = InMemoryReconcileLedger::new();
    let key = intent_key("005930", 1);
    ledger.seed_accepted(&key, "42", "5", "KRW", now)?;

    let rt = runtime()?;
    let target = DbfiReconcileTarget::new(key, "42", "005930");
    let res = rt.block_on(broker.dbfi_reconcile_order(
        &scope(Market::Kr),
        &target,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    match res {
        Observed::Known(snap) => {
            assert_eq!(snap.status, ReconcileStatus::Closed);
            assert_eq!(snap.accepted_qty, Qty::parse("5")?);
            assert_eq!(snap.cumulative_filled, Qty::parse("2")?);
            assert_eq!(snap.confirmed_cancelled, Qty::parse("3")?);
            assert_eq!(snap.open_remaining, Qty::parse("0")?);
            assert_eq!(snap.pages_fetched, 2);
            assert!(snap.cancels.contains_key("43"));
        }
        Observed::Unknown { reason } => return Err(reason.into()),
    }
    assert_eq!(ledger.save_calls(), 1);
    let captured = server.finish()?;
    assert_eq!(captured.len(), 2);
    assert_eq!(
        captured.first().map(|r| r.path.as_str()),
        Some("/api/v1/trading/kr-stock/inquiry/transaction-history")
    );
    assert_eq!(
        captured.get(1).and_then(|r| r.header("cont_key")),
        Some("REC_P2")
    );
    Ok(())
}

#[test]
fn dbfi_reconcile_enforces_fill_monotonicity_and_rejects_regression() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let server = ReconcileLoopbackServer::start(vec![
        json_reply(
            200,
            &json!({
                "rsp_cd": "00000",
                "Out1": [{
                    "OrdNo": 88, "OrgOrdNo": 0, "IsuNo": "A005930",
                    "OrdQty": 5, "AllExecQty": 2, "MrcAbleQty": 3, "OrdTrxPtnCode": 0
                }]
            }),
            "cont_yn: N\r\n",
        )?,
        json_reply(
            200,
            &json!({
                "rsp_cd": "00000",
                "Out1": [{
                    "OrdNo": 88, "OrgOrdNo": 0, "IsuNo": "A005930",
                    "OrdQty": 5, "AllExecQty": 1, "MrcAbleQty": 4, "OrdTrxPtnCode": 0
                }]
            }),
            "cont_yn: N\r\n",
        )?,
        json_reply(
            200,
            &json!({
                "rsp_cd": "00000",
                "Out1": [{
                    "OrdNo": 88, "OrgOrdNo": 0, "IsuNo": "A005930",
                    "OrdQty": 5, "AllExecQty": 5, "MrcAbleQty": 0, "OrdTrxPtnCode": 0
                }]
            }),
            "cont_yn: N\r\n",
        )?,
    ])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(reconcile_config(&server.origin, false)))?;
    let ledger = InMemoryReconcileLedger::new();
    let key = intent_key("005930", 2);
    ledger.seed_accepted(&key, "88", "5", "KRW", now)?;
    let rt = runtime()?;
    let target = DbfiReconcileTarget::new(key.clone(), "88", "005930");
    let kr = scope(Market::Kr);

    let r1 =
        rt.block_on(broker.dbfi_reconcile_order(&kr, &target, &ledger, &clock, deadline()?))?;
    assert!(matches!(r1, Observed::Known(ref s) if s.status == ReconcileStatus::Open));

    let r2 =
        rt.block_on(broker.dbfi_reconcile_order(&kr, &target, &ledger, &clock, deadline()?))?;
    assert!(matches!(r2, Observed::Unknown { ref reason } if reason.contains("regressed")));
    assert_eq!(ledger.save_calls(), 1);
    assert_eq!(
        ledger.reconciled(&key).map(|s| s.cumulative_filled),
        Some(Qty::parse("2")?)
    );

    let r3 =
        rt.block_on(broker.dbfi_reconcile_order(&kr, &target, &ledger, &clock, deadline()?))?;
    assert!(matches!(r3, Observed::Known(ref s) if s.status == ReconcileStatus::Closed));
    assert_eq!(ledger.save_calls(), 2);
    assert_eq!(server.finish()?.len(), 3);
    Ok(())
}

#[test]
fn dbfi_reconcile_rejects_conservation_violation_currency_mismatch_and_incomplete_page(
) -> TestResult {
    let (clock, now) = fixed_clock()?;
    let server = ReconcileLoopbackServer::start(vec![
        json_reply(
            200,
            &json!({
                "rsp_cd": "00000",
                "Out": [{
                    "OrdNo": 500, "OrgOrdNo": 0, "SymCode": "AAPL", "CrcyCode": "USD",
                    "AstkOrdQty": 3, "AstkExecQty": 1, "AstkOrdRmqty": 1
                }]
            }),
            "cont_yn: N\r\n",
        )?,
        json_reply(
            200,
            &json!({
                "rsp_cd": "00000",
                "Out": [{
                    "OrdNo": 500, "OrgOrdNo": 0, "SymCode": "AAPL", "CrcyCode": "KRW",
                    "AstkOrdQty": 3, "AstkExecQty": 3, "AstkOrdRmqty": 0
                }]
            }),
            "cont_yn: N\r\n",
        )?,
        json_reply(
            200,
            &json!({
                "rsp_cd": "00000",
                "Out": [{
                    "OrdNo": 500, "OrgOrdNo": 0, "SymCode": "AAPL", "CrcyCode": "USD",
                    "AstkOrdQty": 3, "AstkExecQty": 3, "AstkOrdRmqty": 0
                }]
            }),
            "cont_yn: Y\r\n",
        )?,
    ])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(reconcile_config(&server.origin, true)))?;
    let ledger = InMemoryReconcileLedger::new();
    let key = intent_key("AAPL", 1);
    ledger.seed_accepted(&key, "500", "3", "USD", now)?;
    let rt = runtime()?;
    let target =
        DbfiReconcileTarget::new(key, "500", "AAPL").with_date_range("20261122", "20261122");
    let us = scope(Market::Us);

    for _ in 0..3 {
        let res =
            rt.block_on(broker.dbfi_reconcile_order(&us, &target, &ledger, &clock, deadline()?))?;
        assert!(matches!(res, Observed::Unknown { .. }));
    }
    assert_eq!(ledger.save_calls(), 0);
    assert_eq!(server.finish()?.len(), 3);
    Ok(())
}

#[test]
fn dbfi_us_reconcile_save_failure_and_recovery_with_confirmed_cancel() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let us_payload = json!({
        "rsp_cd": "00000",
        "Out": [
            {
                "OrdNo": 500, "OrgOrdNo": 0, "SymCode": "AAPL", "CrcyCode": "USD",
                "AstkOrdQty": 3, "AstkExecQty": 1, "AstkOrdRmqty": 0
            },
            {
                "OrdNo": 501, "OrgOrdNo": 500, "SymCode": "AAPL", "CrcyCode": "USD",
                "AstkOrdQty": 2, "OrdTrdTpCode": "2", "OrdTrxPtnCode": "8"
            }
        ]
    });
    let server = ReconcileLoopbackServer::start(vec![
        json_reply(200, &us_payload, "cont_yn: N\r\n")?,
        json_reply(200, &us_payload, "cont_yn: N\r\n")?,
    ])?;
    let broker =
        Broker::read_only(BrokerConfig::new().with_dbfi(reconcile_config(&server.origin, true)))?;
    let ledger = InMemoryReconcileLedger::new();
    let key = intent_key("AAPL", 2);
    ledger.seed_accepted(&key, "500", "3", "USD", now)?;
    let rt = runtime()?;
    let target =
        DbfiReconcileTarget::new(key, "500", "AAPL").with_date_range("20261122", "20261122");
    let us = scope(Market::Us);

    ledger.inject_next_save_failure("sqlite_busy");
    let save_err =
        rt.block_on(broker.dbfi_reconcile_order(&us, &target, &ledger, &clock, deadline()?))?;
    assert!(matches!(save_err, Observed::Unknown { ref reason } if reason.contains("sqlite_busy")));

    let ok =
        rt.block_on(broker.dbfi_reconcile_order(&us, &target, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        ok,
        Observed::Known(ref s)
            if s.status == ReconcileStatus::Closed
                && s.cumulative_filled == Qty::parse("1")?
                && s.confirmed_cancelled == Qty::parse("2")?
                && s.open_remaining == Qty::parse("0")?
    ));
    assert_eq!(server.finish()?.len(), 2);
    Ok(())
}
