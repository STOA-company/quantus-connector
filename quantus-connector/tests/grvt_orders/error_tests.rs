use quantus_connector::{
    grvt_client_order_id, GrvtAttachedTpSl, GrvtErrorKind, GrvtOrderDispatchOutcome,
    GrvtOrderPorts, GrvtOrderSubmitOutcome, GrvtWriteGuard, LedgerState, OrderSide,
};
use serde_json::json;

use crate::{
    server::{MockGrvtOrderServer, ServerReply},
    support::{
        base_limit_order, clock, deadline, dec, demo_scope, intent_for, order_approval,
        order_client, policy_with_max, runtime, valid_link_record, ConfigurableLinkStore,
        OrderTestLedger, RecordingSigner, TestResult,
    },
    wire_tests::ok_order_reply,
};

fn wire_error_replies(secret_msg: &str) -> Vec<ServerReply> {
    vec![
        ServerReply::login_ok(),
        ServerReply::json(
            400,
            json!({"code": 2012, "message": secret_msg}).to_string(),
        ),
        ServerReply::json(
            400,
            json!({"code": 2090, "message": secret_msg}).to_string(),
        ),
        ServerReply::json_with_retry_after(
            429,
            "17",
            json!({"code": 1006, "message": secret_msg}).to_string(),
        ),
        ServerReply::json(
            200,
            json!({
                "result": {
                    "order_id": "oid-ov",
                    "state": {
                        "status": "REJECTED",
                        "reject_reason": "OVERLAPPING_CLIENT_ORDER_ID"
                    }
                }
            })
            .to_string(),
        ),
    ]
}

#[test]
fn wire_error_classifications_and_raw_message_exclusion() -> TestResult {
    let secret_msg = "SECRET_EXCHANGE_MESSAGE_MUST_NOT_LEAK";
    let server = MockGrvtOrderServer::start(wire_error_replies(secret_msg))?;
    let client = order_client(&server.origin)?;
    let rt = runtime()?;
    let clk = clock()?;
    let scope = demo_scope();
    let policy = policy_with_max(&scope, "50000")?;
    let ledger = OrderTestLedger::new();
    let links = ConfigurableLinkStore::with(Some(valid_link_record()?));
    let signer = RecordingSigner::new();
    let ports = GrvtOrderPorts {
        ledger: &ledger,
        links: &links,
        signer: &signer,
    };
    let req = base_limit_order()?;

    let mut outcomes = Vec::new();
    for seq in 30..34_u32 {
        let intent = intent_for(seq, OrderSide::Buy);
        let approval = order_approval(&scope, &intent, &req)?;
        let guard = GrvtWriteGuard {
            policy: &policy,
            approval: &approval,
            intent_key: &intent,
            scope: &scope,
        };
        let out = rt.block_on(client.submit_order(&guard, &req, &ports, &clk, deadline()?))?;
        assert!(!format!("{out:?}").contains(secret_msg));
        if let Some(rec) = ledger.record(&intent) {
            assert!(!format!("{rec:?}").contains(secret_msg));
        }
        outcomes.push(out);
    }
    assert!(matches!(
        outcomes.first(),
        Some(GrvtOrderSubmitOutcome::Dispatched {
            outcome: GrvtOrderDispatchOutcome::Unknown { .. },
            ..
        })
    ));
    assert!(matches!(
        outcomes.get(1),
        Some(GrvtOrderSubmitOutcome::Dispatched {
            outcome: GrvtOrderDispatchOutcome::Rejected {
                kind: GrvtErrorKind::OpenOrdersLimit,
                ..
            },
            ..
        })
    ));
    assert!(matches!(
        outcomes.get(2),
        Some(GrvtOrderSubmitOutcome::Dispatched {
            outcome: GrvtOrderDispatchOutcome::Rejected {
                kind: GrvtErrorKind::RateLimited {
                    retry_after_secs: 17
                },
                ..
            },
            ..
        })
    ));
    assert!(matches!(
        outcomes.get(3),
        Some(GrvtOrderSubmitOutcome::Dispatched {
            outcome: GrvtOrderDispatchOutcome::Unknown { .. },
            ..
        })
    ));
    drop(server.finish()?);
    Ok(())
}

#[test]
fn record_outcome_failure_returns_unknown_never_accepted() -> TestResult {
    let intent = intent_for(34, OrderSide::Buy);
    let cid = grvt_client_order_id(&intent.client_order_id());
    let server = MockGrvtOrderServer::start(vec![
        ServerReply::login_ok(),
        ServerReply::json(200, ok_order_reply("oid-ledger-fail", &cid)),
    ])?;
    let client = order_client(&server.origin)?;
    let rt = runtime()?;
    let clk = clock()?;
    let scope = demo_scope();
    let policy = policy_with_max(&scope, "50000")?;
    let ledger = OrderTestLedger::new();
    ledger.fail_next_record_outcome("ledger_disk_error");
    let links = ConfigurableLinkStore::with(Some(valid_link_record()?));
    let signer = RecordingSigner::new();
    let ports = GrvtOrderPorts {
        ledger: &ledger,
        links: &links,
        signer: &signer,
    };
    let req = base_limit_order()?;
    let approval = order_approval(&scope, &intent, &req)?;
    let guard = GrvtWriteGuard {
        policy: &policy,
        approval: &approval,
        intent_key: &intent,
        scope: &scope,
    };
    let out = rt.block_on(client.submit_order(&guard, &req, &ports, &clk, deadline()?))?;
    assert!(matches!(
        out,
        GrvtOrderSubmitOutcome::Dispatched {
            outcome: GrvtOrderDispatchOutcome::Unknown { .. },
            record: None,
            ..
        }
    ));
    drop(server.finish()?);
    Ok(())
}

fn bulk_reply_with_legs(
    parent_cid: &str,
    tp_leg: serde_json::Value,
    sl_leg: serde_json::Value,
) -> String {
    json!({
        "result": {
            "orders": [
                {
                    "order_id": "oid-bulk-parent",
                    "metadata": {"client_order_id": parent_cid},
                    "legs": [{"instrument": "BTC_USDT_Perp", "size": "0.1", "is_buying_asset": true}],
                    "state": {"status": "OPEN", "traded_size": ["0"]}
                },
                tp_leg,
                sl_leg
            ]
        }
    })
    .to_string()
}

fn malformed_bulk_cases(
    secret_msg: &str,
) -> (
    Vec<ServerReply>,
    Vec<(quantus_connector::IntentKey, &'static str)>,
) {
    let mut replies = vec![ServerReply::login_ok()];
    let mut cases = Vec::new();
    for (idx, seq) in (35_u32..39_u32).enumerate() {
        let intent = intent_for(seq, OrderSide::Buy);
        let base_key = intent.client_order_id();
        let p_cid = grvt_client_order_id(&base_key);
        let tp_cid = grvt_client_order_id(&format!("{base_key}:tp"));
        let sl_cid = grvt_client_order_id(&format!("{base_key}:sl"));
        let (tp, sl, expected_reason) = match idx {
            0 => (
                json!({"order_id": "oid-tp", "metadata": {"client_order_id": tp_cid}, "state": {"status": "PENDING"}}),
                json!({
                    "order_id": "0x00",
                    "metadata": {"client_order_id": sl_cid},
                    "state": {"status": "REJECTED", "reject_reason": "INVALID_ORDER_TYPE", "message": secret_msg}
                }),
                "grvt_bulk_attached_rejected:INVALID_ORDER_TYPE",
            ),
            1 => (
                json!({"order_id": "oid-tp", "metadata": {"client_order_id": "99999999999999999999"}, "state": {"status": "PENDING"}}),
                json!({"order_id": "oid-sl", "metadata": {"client_order_id": sl_cid}, "state": {"status": "PENDING"}}),
                "grvt_bulk_attached_client_order_id_mismatch",
            ),
            2 => (
                json!({"order_id": "oid-tp", "metadata": {"client_order_id": tp_cid}, "state": {"status": "PENDING"}}),
                json!({"order_id": "oid-sl", "metadata": {"client_order_id": sl_cid}, "state": {"status": "MYSTERY_STATUS"}}),
                "grvt_bulk_attached_unexpected_status:UNRECOGNIZED",
            ),
            _ => (
                json!({"order_id": "oid-tp", "state": {"status": "PENDING"}}),
                json!({"order_id": "oid-sl", "metadata": {"client_order_id": sl_cid}, "state": {"status": "PENDING"}}),
                "grvt_bulk_attached_missing_client_order_id",
            ),
        };
        replies.push(ServerReply::json(200, bulk_reply_with_legs(&p_cid, tp, sl)));
        cases.push((intent, expected_reason));
    }
    (replies, cases)
}

#[test]
fn bulk_tpsl_attached_leg_rejected_unrecognized_or_cid_mismatch_returns_unknown() -> TestResult {
    let secret_msg = "RAW_SL_REJECT_TEXT_MUST_NOT_LEAK";
    let (replies, cases) = malformed_bulk_cases(secret_msg);
    let server = MockGrvtOrderServer::start(replies)?;
    let client = order_client(&server.origin)?;
    let rt = runtime()?;
    let clk = clock()?;
    let scope = demo_scope();
    let policy = policy_with_max(&scope, "50000")?;
    let ledger = OrderTestLedger::new();
    let links = ConfigurableLinkStore::with(Some(valid_link_record()?));
    let signer = RecordingSigner::new();
    let ports = GrvtOrderPorts {
        ledger: &ledger,
        links: &links,
        signer: &signer,
    };
    let mut req = base_limit_order()?;
    req.attached_tp_sl = Some(GrvtAttachedTpSl {
        tp_price: Some(dec("75000")?),
        sl_price: Some(dec("65000")?),
    });

    for (intent, expected_reason) in cases {
        let approval = order_approval(&scope, &intent, &req)?;
        let guard = GrvtWriteGuard {
            policy: &policy,
            approval: &approval,
            intent_key: &intent,
            scope: &scope,
        };
        let out = rt.block_on(client.submit_order(&guard, &req, &ports, &clk, deadline()?))?;
        let GrvtOrderSubmitOutcome::Dispatched {
            outcome: GrvtOrderDispatchOutcome::Unknown { reason },
            ..
        } = out
        else {
            return Err("expected Unknown for malformed/rejected attached TP/SL leg".into());
        };
        assert_eq!(reason, expected_reason);
        assert!(!reason.contains(secret_msg));
        assert!(matches!(
            ledger.record(&intent).map(|r| r.state),
            Some(LedgerState::Unknown { .. })
        ));
    }
    let seen = server.finish()?;
    assert_eq!(
        seen.iter()
            .filter(|r| r.path == "/full/v2/bulk_orders")
            .count(),
        4
    );
    Ok(())
}
