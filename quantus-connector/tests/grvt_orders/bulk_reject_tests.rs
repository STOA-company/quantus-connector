use quantus_connector::{
    grvt_client_order_id, GrvtAttachedTpSl, GrvtErrorKind, GrvtOrderDispatchOutcome,
    GrvtOrderPorts, GrvtOrderSubmitOutcome, GrvtRejectReason, GrvtWriteGuard, IntentKey,
    LedgerState, OrderSide,
};
use serde_json::json;

use crate::{
    server::{MockGrvtOrderServer, ServerReply},
    support::{
        base_limit_order, clock, deadline, dec, demo_scope, intent_for, order_approval,
        order_client, policy_with_max, runtime, valid_link_record, ConfigurableLinkStore,
        OrderTestLedger, RecordingSigner, TestResult,
    },
};

fn bulk_parent_rejected_payload(
    intent: &IntentKey,
    parent_reason: &str,
    tp_status: &str,
    sl_status: &str,
) -> serde_json::Value {
    let base = intent.client_order_id();
    let parent_cid = grvt_client_order_id(&base);
    let tp_cid = grvt_client_order_id(&format!("{base}:tp"));
    let sl_cid = grvt_client_order_id(&format!("{base}:sl"));
    json!({
        "result": {
            "orders": [
                {
                    "order_id": "0x00",
                    "metadata": {"client_order_id": parent_cid},
                    "state": {
                        "status": "REJECTED",
                        "reject_reason": parent_reason,
                        "message": "SECRET_PARENT_MSG"
                    }
                },
                {
                    "order_id": "0x00",
                    "metadata": {"client_order_id": tp_cid},
                    "state": {"status": tp_status, "reject_reason": "INVALID_ORDER_TYPE"}
                },
                {
                    "order_id": "0x00",
                    "metadata": {"client_order_id": sl_cid},
                    "state": {"status": sl_status, "reject_reason": "INVALID_ORDER_TYPE"}
                }
            ]
        }
    })
}

fn bulk_parent_rejected_reply(
    intent: &IntentKey,
    parent_reason: &str,
    tp_status: &str,
    sl_status: &str,
) -> ServerReply {
    ServerReply::json(
        200,
        bulk_parent_rejected_payload(intent, parent_reason, tp_status, sl_status).to_string(),
    )
}

fn bulk_parent_rejected_reply_mutating_leg(
    intent: &IntentKey,
    parent_reason: &str,
    leg_index: usize,
    mutate: impl FnOnce(&mut serde_json::Value),
) -> ServerReply {
    let mut payload = bulk_parent_rejected_payload(intent, parent_reason, "REJECTED", "REJECTED");
    if let Some(leg) = payload
        .get_mut("result")
        .and_then(|r| r.get_mut("orders"))
        .and_then(serde_json::Value::as_array_mut)
        .and_then(|orders| orders.get_mut(leg_index))
    {
        mutate(leg);
    }
    ServerReply::json(200, payload.to_string())
}

fn submit_bulk_case(
    rt: &tokio::runtime::Runtime,
    client: &quantus_connector::GrvtOrderClient,
    ledger: &OrderTestLedger,
    intent: &IntentKey,
) -> Result<GrvtOrderSubmitOutcome, Box<dyn std::error::Error>> {
    let scope = demo_scope();
    let policy = policy_with_max(&scope, "50000")?;
    let links = ConfigurableLinkStore::with(Some(valid_link_record()?));
    let signer = RecordingSigner::new();
    let ports = GrvtOrderPorts {
        ledger,
        links: &links,
        signer: &signer,
    };
    let mut req = base_limit_order()?;
    req.attached_tp_sl = Some(GrvtAttachedTpSl {
        tp_price: Some(dec("75000")?),
        sl_price: Some(dec("65000")?),
    });
    let approval = order_approval(&scope, intent, &req)?;
    let guard = GrvtWriteGuard {
        policy: &policy,
        approval: &approval,
        intent_key: intent,
        scope: &scope,
    };
    Ok(rt.block_on(client.submit_order(&guard, &req, &ports, &clock()?, deadline()?))?)
}

#[test]
fn bulk_parent_rejected_with_rejected_attached_legs_returns_rejected_not_unknown() -> TestResult {
    let i_margin = intent_for(60, OrderSide::Buy);
    let i_post_only = intent_for(61, OrderSide::Buy);
    let i_inconc = intent_for(62, OrderSide::Buy);
    let i_active_leg = intent_for(63, OrderSide::Buy);

    let server = MockGrvtOrderServer::start(vec![
        ServerReply::login_ok(),
        bulk_parent_rejected_reply(&i_margin, "BELOW_MARGIN", "REJECTED", "REJECTED"),
        bulk_parent_rejected_reply(&i_post_only, "FAIL_POST_ONLY", "REJECTED", "REJECTED"),
        bulk_parent_rejected_reply(
            &i_inconc,
            "OVERLAPPING_CLIENT_ORDER_ID",
            "REJECTED",
            "REJECTED",
        ),
        bulk_parent_rejected_reply(&i_active_leg, "BELOW_MARGIN", "OPEN", "REJECTED"),
    ])?;
    let client = order_client(&server.origin)?;
    let rt = runtime()?;
    let ledger = OrderTestLedger::new();

    // 1) Parent definite REJECTED (BELOW_MARGIN) + attached REJECTED -> Rejected!
    let out0 = submit_bulk_case(&rt, &client, &ledger, &i_margin)?;
    assert!(!format!("{out0:?}").contains("SECRET_PARENT_MSG"));
    assert!(matches!(
        out0,
        GrvtOrderSubmitOutcome::Dispatched {
            outcome: GrvtOrderDispatchOutcome::Rejected {
                kind: GrvtErrorKind::InsufficientFunds,
                reject_reason: Some(GrvtRejectReason::BelowMargin),
                ..
            },
            ..
        }
    ));
    assert!(matches!(
        ledger.record(&i_margin).map(|r| r.state),
        Some(LedgerState::Rejected { .. })
    ));

    // 2) Parent definite REJECTED (FAIL_POST_ONLY) + attached REJECTED -> Rejected!
    let out1 = submit_bulk_case(&rt, &client, &ledger, &i_post_only)?;
    assert!(matches!(
        out1,
        GrvtOrderSubmitOutcome::Dispatched {
            outcome: GrvtOrderDispatchOutcome::Rejected {
                kind: GrvtErrorKind::InvalidOrder,
                reject_reason: Some(GrvtRejectReason::FailPostOnly),
                ..
            },
            ..
        }
    ));

    // 3) Parent inconclusive REJECTED (OVERLAPPING_CLIENT_ORDER_ID) -> remains Unknown.
    let out2 = submit_bulk_case(&rt, &client, &ledger, &i_inconc)?;
    assert!(matches!(
        out2,
        GrvtOrderSubmitOutcome::Dispatched {
            outcome: GrvtOrderDispatchOutcome::Unknown { ref reason },
            ..
        } if reason == "grvt_rejected_inconclusive:OVERLAPPING_CLIENT_ORDER_ID"
    ));
    assert!(matches!(
        ledger.record(&i_inconc).map(|r| r.state),
        Some(LedgerState::Unknown { .. })
    ));

    // 4) Parent REJECTED while an attached leg is unexpectedly OPEN -> fails closed to Unknown.
    let out3 = submit_bulk_case(&rt, &client, &ledger, &i_active_leg)?;
    assert!(matches!(
        out3,
        GrvtOrderSubmitOutcome::Dispatched {
            outcome: GrvtOrderDispatchOutcome::Unknown { ref reason },
            ..
        } if reason == "grvt_bulk_parent_rejected_attached_active"
    ));
    assert!(matches!(
        ledger.record(&i_active_leg).map(|r| r.state),
        Some(LedgerState::Unknown { .. })
    ));

    let seen = server.finish()?;
    assert_eq!(
        seen.iter()
            .filter(|r| r.path == "/full/v2/bulk_orders")
            .count(),
        4
    );
    Ok(())
}

fn unverified_attached_leg_replies(
    intents: &[IntentKey; 7],
) -> (Vec<ServerReply>, [(&IntentKey, &'static str); 6]) {
    let [i_cancelled_ok, i_triggered, i_missing_state, i_cid_mismatch, i_non_object, i_missing_status, i_missing_cid] =
        intents;
    let replies = vec![
        ServerReply::login_ok(),
        // 1) Parent REJECTED(BELOW_MARGIN) + attached cid match & REJECTED/CANCELLED -> Rejected
        bulk_parent_rejected_reply(i_cancelled_ok, "BELOW_MARGIN", "REJECTED", "CANCELLED"),
        // 2) Parent REJECTED + attached leg status "TRIGGERED" (outside allowlist) -> Unknown
        bulk_parent_rejected_reply(i_triggered, "BELOW_MARGIN", "TRIGGERED", "REJECTED"),
        // 3) Parent REJECTED + attached leg missing `state` object -> Unknown
        bulk_parent_rejected_reply_mutating_leg(i_missing_state, "BELOW_MARGIN", 1, |leg| {
            if let Some(obj) = leg.as_object_mut() {
                obj.remove("state");
            }
        }),
        // 4) Parent REJECTED + attached leg client_order_id mismatch -> Unknown
        bulk_parent_rejected_reply_mutating_leg(i_cid_mismatch, "BELOW_MARGIN", 2, |leg| {
            if let Some(meta) = leg
                .get_mut("metadata")
                .and_then(serde_json::Value::as_object_mut)
            {
                meta.insert("client_order_id".to_owned(), json!("99999999999999999999"));
            }
        }),
        // 5) Parent REJECTED + attached leg is non-object -> Unknown
        bulk_parent_rejected_reply_mutating_leg(i_non_object, "BELOW_MARGIN", 1, |leg| {
            *leg = json!("unexpected-string-leg");
        }),
        // 6) Parent REJECTED + attached leg has empty status string -> Unknown
        bulk_parent_rejected_reply(i_missing_status, "BELOW_MARGIN", "", "REJECTED"),
        // 7) Parent REJECTED + attached leg missing metadata.client_order_id -> Unknown
        bulk_parent_rejected_reply_mutating_leg(i_missing_cid, "BELOW_MARGIN", 2, |leg| {
            if let Some(meta) = leg
                .get_mut("metadata")
                .and_then(serde_json::Value::as_object_mut)
            {
                meta.remove("client_order_id");
            }
        }),
    ];
    let fail_closed = [
        (
            i_triggered,
            "grvt_bulk_parent_rejected_attached_unverified:unrecognized_status",
        ),
        (
            i_missing_state,
            "grvt_bulk_parent_rejected_attached_unverified:missing_state",
        ),
        (
            i_cid_mismatch,
            "grvt_bulk_parent_rejected_attached_unverified:client_order_id_mismatch",
        ),
        (
            i_non_object,
            "grvt_bulk_parent_rejected_attached_unverified:row_not_object",
        ),
        (
            i_missing_status,
            "grvt_bulk_parent_rejected_attached_unverified:missing_status",
        ),
        (
            i_missing_cid,
            "grvt_bulk_parent_rejected_attached_unverified:missing_client_order_id",
        ),
    ];
    (replies, fail_closed)
}

#[test]
fn bulk_parent_rejected_fails_closed_on_unverified_attached_legs() -> TestResult {
    let intents = [
        intent_for(70, OrderSide::Buy),
        intent_for(71, OrderSide::Buy),
        intent_for(72, OrderSide::Buy),
        intent_for(73, OrderSide::Buy),
        intent_for(74, OrderSide::Buy),
        intent_for(75, OrderSide::Buy),
        intent_for(76, OrderSide::Buy),
    ];
    let (replies, fail_closed_cases) = unverified_attached_leg_replies(&intents);
    let server = MockGrvtOrderServer::start(replies)?;
    let client = order_client(&server.origin)?;
    let rt = runtime()?;
    let ledger = OrderTestLedger::new();

    // Case 1: matching cid + REJECTED/CANCELLED keeps definite Rejected.
    let [i_cancelled_ok, ..] = &intents;
    let ok_out = submit_bulk_case(&rt, &client, &ledger, i_cancelled_ok)?;
    assert!(!format!("{ok_out:?}").contains("SECRET_PARENT_MSG"));
    assert!(matches!(
        ok_out,
        GrvtOrderSubmitOutcome::Dispatched {
            outcome: GrvtOrderDispatchOutcome::Rejected {
                kind: GrvtErrorKind::InsufficientFunds,
                reject_reason: Some(GrvtRejectReason::BelowMargin),
                ..
            },
            ..
        }
    ));
    assert!(matches!(
        ledger.record(i_cancelled_ok).map(|r| r.state),
        Some(LedgerState::Rejected { .. })
    ));

    // Cases 2-7: every unverified attached leg fails closed to Unknown and NEVER closes ledger as Rejected.
    for (intent, expected_reason) in fail_closed_cases {
        let out = submit_bulk_case(&rt, &client, &ledger, intent)?;
        assert!(!format!("{out:?}").contains("SECRET_PARENT_MSG"));
        assert!(matches!(
            out,
            GrvtOrderSubmitOutcome::Dispatched {
                outcome: GrvtOrderDispatchOutcome::Unknown { ref reason },
                ..
            } if reason == expected_reason
        ));
        let state = ledger.record(intent).map(|r| r.state);
        assert!(matches!(state, Some(LedgerState::Unknown { .. })));
        assert!(!matches!(state, Some(LedgerState::Rejected { .. })));
    }

    assert_eq!(ledger.claim_count(), 7);
    let seen = server.finish()?;
    assert_eq!(
        seen.iter()
            .filter(|r| r.path == "/full/v2/bulk_orders")
            .count(),
        7
    );
    Ok(())
}
