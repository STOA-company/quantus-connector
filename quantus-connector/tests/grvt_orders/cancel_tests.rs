use qb_types::{Observed, Secret};
use quantus_connector::{
    grvt_client_order_id, Broker, BrokerConfig, GrvtCancelOrderRequest, GrvtCancelOutcome,
    GrvtCancelSubmitOutcome, GrvtConfig, GrvtEndpointOverrides, GrvtEnv, GrvtOrderError,
    GrvtOrderLookup, GrvtOrderPorts, GrvtOrderStatus, GrvtWriteGuard, LedgerState, OrderSide,
};
use serde_json::json;

use crate::{
    server::{MockGrvtOrderServer, ServerReply},
    support::{
        base_limit_order, cancel_approval, clock, deadline, demo_scope, intent_for, order_approval,
        order_client, policy_with_max, runtime, valid_link_record, ConfigurableLinkStore,
        OrderTestLedger, RecordingSigner, TestResult, SUB_ACCOUNT_ID, SYNTH_API_KEY,
    },
    wire_tests::ok_order_reply,
};

#[test]
fn cancel_order_rejects_missing_or_mismatched_ledger_binding_with_zero_http() -> TestResult {
    let orig_intent = intent_for(40, OrderSide::Buy);
    let cancel_intent = intent_for(41, OrderSide::Buy);
    let orig_cid = grvt_client_order_id(&orig_intent.client_order_id());
    let server = MockGrvtOrderServer::start(vec![
        ServerReply::login_ok(),
        ServerReply::json(200, ok_order_reply("oid-cancel-1", &orig_cid)),
    ])?;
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

    let req = GrvtCancelOrderRequest {
        sub_account_id: SUB_ACCOUNT_ID.to_owned(),
        instrument: "BTC_USDT_Perp".to_owned(),
        original_intent_key: orig_intent.clone(),
        order_id: "oid-cancel-1".to_owned(),
    };
    let approval = cancel_approval(&scope, &cancel_intent, &req)?;
    let guard = GrvtWriteGuard {
        policy: &policy,
        approval: &approval,
        intent_key: &cancel_intent,
        scope: &scope,
    };
    assert!(matches!(
        rt.block_on(client.cancel_order(&guard, &req, &ledger, &links, &clk, deadline()?)),
        Err(GrvtOrderError::PreSendRejected { .. })
    ));
    assert_eq!(ledger.claim_count(), 0);

    let orig_req = base_limit_order()?;
    let a_orig = order_approval(&scope, &orig_intent, &orig_req)?;
    let g_orig = GrvtWriteGuard {
        policy: &policy,
        approval: &a_orig,
        intent_key: &orig_intent,
        scope: &scope,
    };
    drop(rt.block_on(client.submit_order(&g_orig, &orig_req, &ports, &clk, deadline()?))?);

    let wrong_oid = GrvtCancelOrderRequest {
        order_id: "oid-OTHER".to_owned(),
        ..req
    };
    let a_wrong = cancel_approval(&scope, &cancel_intent, &wrong_oid)?;
    let g_wrong = GrvtWriteGuard {
        policy: &policy,
        approval: &a_wrong,
        intent_key: &cancel_intent,
        scope: &scope,
    };
    assert!(matches!(
        rt.block_on(client.cancel_order(&g_wrong, &wrong_oid, &ledger, &links, &clk, deadline()?)),
        Err(GrvtOrderError::PreSendRejected { .. })
    ));
    assert_eq!(
        server
            .finish()?
            .iter()
            .filter(|r| r.path == "/full/v1/cancel_order")
            .count(),
        0
    );
    Ok(())
}

fn cancel_confirm_replies(orig_cid: &str) -> Vec<ServerReply> {
    vec![
        ServerReply::login_ok(),
        ServerReply::json(200, ok_order_reply("oid-cancel-2", orig_cid)),
        ServerReply::json(200, json!({"result": {"ack": true}}).to_string()),
        ServerReply::login_ok(),
        ServerReply::json(
            200,
            json!({
                "result": {
                    "order_id": "oid-cancel-2",
                    "metadata": {"client_order_id": orig_cid},
                    "legs": [{"instrument": "BTC_USDT_Perp", "size": "0.1", "is_buying_asset": true}],
                    "state": {"status": "CANCELLED", "traded_size": ["0"]}
                }
            })
            .to_string(),
        ),
    ]
}

fn confirm_readonly_status(
    rt: &tokio::runtime::Runtime,
    origin: &str,
    scope: &quantus_connector::Scope,
    order_id: &str,
) -> Result<GrvtOrderStatus, Box<dyn std::error::Error>> {
    let broker = Broker::read_only(
        BrokerConfig::new().with_grvt(
            GrvtConfig::new(
                GrvtEnv::Testnet,
                Secret::new(SYNTH_API_KEY.to_owned()),
                SUB_ACCOUNT_ID,
            )
            .with_endpoint_overrides(GrvtEndpointOverrides::single(origin)),
        ),
    )?;
    let clk = clock()?;
    let Observed::Known(snap) = rt.block_on(broker.grvt_order_status(
        scope,
        &GrvtOrderLookup::by_order_id("BTC_USDT_Perp", order_id),
        &clk,
        deadline()?,
    ))?
    else {
        return Err("expected Known order status after cancel".into());
    };
    Ok(snap.status)
}

#[test]
fn cancel_order_returns_pending_reconcile_until_readonly_status_confirms() -> TestResult {
    let orig_intent = intent_for(42, OrderSide::Buy);
    let cancel_intent = intent_for(43, OrderSide::Buy);
    let orig_cid = grvt_client_order_id(&orig_intent.client_order_id());
    let server = MockGrvtOrderServer::start(cancel_confirm_replies(&orig_cid))?;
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

    let orig_req = base_limit_order()?;
    let a_orig = order_approval(&scope, &orig_intent, &orig_req)?;
    let g_orig = GrvtWriteGuard {
        policy: &policy,
        approval: &a_orig,
        intent_key: &orig_intent,
        scope: &scope,
    };
    drop(rt.block_on(client.submit_order(&g_orig, &orig_req, &ports, &clk, deadline()?))?);

    let cancel_req = GrvtCancelOrderRequest {
        sub_account_id: SUB_ACCOUNT_ID.to_owned(),
        instrument: "BTC_USDT_Perp".to_owned(),
        original_intent_key: orig_intent,
        order_id: "oid-cancel-2".to_owned(),
    };
    let a_cancel = cancel_approval(&scope, &cancel_intent, &cancel_req)?;
    let g_cancel = GrvtWriteGuard {
        policy: &policy,
        approval: &a_cancel,
        intent_key: &cancel_intent,
        scope: &scope,
    };
    let out = rt.block_on(client.cancel_order(
        &g_cancel,
        &cancel_req,
        &ledger,
        &links,
        &clk,
        deadline()?,
    ))?;
    assert!(matches!(
        out,
        GrvtCancelSubmitOutcome::Dispatched {
            outcome: GrvtCancelOutcome::CancelPendingReconcile { .. },
            ..
        }
    ));
    assert!(matches!(
        ledger.record(&cancel_intent).map(|r| r.state),
        Some(LedgerState::Unknown { .. })
    ));
    assert_eq!(
        confirm_readonly_status(&rt, &server.origin, &scope, "oid-cancel-2")?,
        GrvtOrderStatus::Cancelled
    );
    assert_eq!(
        server
            .finish()?
            .iter()
            .filter(|r| r.path == "/full/v1/cancel_order")
            .count(),
        1
    );
    Ok(())
}
