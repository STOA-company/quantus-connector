use quantus_connector::{
    okx_batch_row_cl_ord_id, Mode, OAuthConnectionState, OAuthStateBinding, OkxBrokerCode,
    OkxCancelOrderRequest, OkxCancelOutcome, OkxCancelSubmitOutcome, OkxOAuthOrderBinding,
    OkxOAuthOrderGate, OkxOrderDispatchOutcome, OkxOrderError, OkxOrderRowOutcome,
    OkxOrderSubmitOutcome, OrderSide, Product,
};
use serde_json::Value;

use crate::{
    ledger::CountingLedger,
    oauth_store::{oauth_manager, TestOAuthStore},
    support::{
        approval_batch, approval_cancel, approval_single, clock_at, deadline, intent_key,
        make_guard, policy, runtime, scope, swap_req, CapturedHttp, MockLoopback, TestResult,
        BASE_TS, TEST_BROKER_CODE,
    },
};

pub fn seed_active_oauth_connection(
    rt: &tokio::runtime::Runtime,
    store: &TestOAuthStore,
    conn_id: &str,
    token: &str,
) -> Result<quantus_connector::OkxOAuthManager, Box<dyn std::error::Error>> {
    let token_srv = MockLoopback::start(vec![(
        200,
        format!(
            r#"{{"access_token":"{token}","refresh_token":"ref-{token}","expires_in":3600,"refresh_expires_in":259200,"scope":"trade"}}"#
        ),
    )])?;
    let mgr = oauth_manager(&token_srv.origin)?;
    let binding = OAuthStateBinding {
        state: format!("st-{conn_id}"),
        user_id: "user-prod-1".to_owned(),
        session_id: "sess-prod-1".to_owned(),
        environment: Mode::Paper,
    };
    store.insert_state(binding.clone());
    drop(rt.block_on(mgr.exchange_code(
        conn_id,
        &binding,
        "auth-code-1",
        store,
        &clock_at(BASE_TS)?,
        deadline()?,
    ))?);
    assert_eq!(token_srv.finish()?.len(), 1);
    store.bind_account(conn_id, Some("acct-prod-01"));
    Ok(mgr)
}

fn assert_oauth_headers(seen: &[CapturedHttp], expected_bearer: &str) {
    for req in seen {
        assert_eq!(req.header("authorization"), Some(expected_bearer));
        assert_eq!(req.header("x-simulated-trading"), Some("1"));
        assert_eq!(req.header("ok-access-key"), None);
    }
}

#[test]
fn oauth_order_gate_active_dispatches_single_and_cancel_with_live_bearer_and_tag() -> TestResult {
    let rt = runtime()?;
    let store = TestOAuthStore::new();
    let mgr = seed_active_oauth_connection(&rt, &store, "conn-live-1", "live-bearer-tok")?;
    let okx_srv = MockLoopback::start(vec![
        (
            200,
            r#"{"code":"0","msg":"","data":[{"ordId":"ord-oa-1","clOrdId":"ok","sCode":"0","sMsg":""}]}"#
                .to_owned(),
        ),
        (
            200,
            r#"{"code":"0","msg":"","data":[{"ordId":"ord-oa-1","clOrdId":"ok","sCode":"0","sMsg":""}]}"#
                .to_owned(),
        ),
    ])?;
    let gate = OkxOAuthOrderGate::new(&okx_srv.origin, OkxBrokerCode::parse(TEST_BROKER_CODE)?)?;
    let ledger = CountingLedger::new();
    let sc = scope(Product::Linear, Mode::Paper);
    let pol = policy(&sc, "500000", BASE_TS + 10_000)?;
    let clock = clock_at(BASE_TS + 60)?;
    let bind = OkxOAuthOrderBinding {
        connection_id: "conn-live-1",
        manager: &mgr,
        store: &store,
        deadline: deadline()?,
    };

    let req1 = swap_req("BTC-USDT-SWAP", "1", "50000", None, None)?;
    let key1 = intent_key("BTC-USDT-SWAP", OrderSide::Buy, 1);
    let app1 = approval_single(&sc, &key1, &req1)?;
    let g1 = make_guard(&pol, &app1, &key1, &sc);
    let out1 = rt.block_on(gate.submit_order(&bind, &g1, &req1, None, &ledger, &clock))?;
    assert!(matches!(
        out1,
        OkxOrderSubmitOutcome::Dispatched {
            outcome: OkxOrderDispatchOutcome::Single(OkxOrderRowOutcome::Accepted { ref ord_id, .. }),
            ..
        } if ord_id == "ord-oa-1"
    ));

    let cancel = OkxCancelOrderRequest {
        inst_id: "BTC-USDT-SWAP".to_owned(),
        ord_id: Some("ord-oa-1".to_owned()),
        cl_ord_id: None,
    };
    let key2 = intent_key("BTC-USDT-SWAP", OrderSide::Buy, 2);
    let app2 = approval_cancel(&sc, &key2, &cancel)?;
    let g2 = make_guard(&pol, &app2, &key2, &sc);
    let out2 = rt.block_on(gate.cancel_order(&bind, &g2, &cancel, &ledger, &clock))?;
    assert!(matches!(
        out2,
        OkxCancelSubmitOutcome::Dispatched {
            outcome: OkxCancelOutcome::CancelAck { .. },
            ..
        }
    ));

    let seen = okx_srv.finish()?;
    assert_eq!(seen.len(), 2);
    assert_eq!(ledger.claim_calls(), 2);
    assert_oauth_headers(&seen, "Bearer live-bearer-tok");
    let body: Value = serde_json::from_slice(&seen.first().ok_or("missing post")?.raw_body)?;
    assert_eq!(
        body.get("tag").and_then(Value::as_str),
        Some(TEST_BROKER_CODE)
    );
    assert_eq!(
        body.get("clOrdId").and_then(Value::as_str),
        Some(key1.client_order_id().as_str())
    );
    Ok(())
}

#[test]
fn oauth_order_gate_active_dispatches_batch_with_auto_row_cl_ord_ids() -> TestResult {
    let rt = runtime()?;
    let store = TestOAuthStore::new();
    let mgr = seed_active_oauth_connection(&rt, &store, "conn-batch-1", "batch-bearer-tok")?;
    let okx_srv = MockLoopback::start(vec![(
        200,
        r#"{"code":"0","msg":"","data":[{"ordId":"ord-b1","clOrdId":"b1","sCode":"0","sMsg":""},{"ordId":"ord-b2","clOrdId":"b2","sCode":"0","sMsg":""}]}"#
            .to_owned(),
    )])?;
    let gate = OkxOAuthOrderGate::new(&okx_srv.origin, OkxBrokerCode::parse(TEST_BROKER_CODE)?)?;
    let ledger = CountingLedger::new();
    let sc = scope(Product::Linear, Mode::Paper);
    let pol = policy(&sc, "500000", BASE_TS + 10_000)?;
    let bind = OkxOAuthOrderBinding {
        connection_id: "conn-batch-1",
        manager: &mgr,
        store: &store,
        deadline: deadline()?,
    };
    let batch = [
        swap_req("BTC-USDT-SWAP", "1", "50000", None, None)?,
        swap_req("BTC-USDT-SWAP", "2", "50100", None, None)?,
    ];
    let key = intent_key("BTC-USDT-SWAP", OrderSide::Buy, 5);
    let app = approval_batch(&sc, &key, &batch)?;
    let g = make_guard(&pol, &app, &key, &sc);
    drop(rt.block_on(gate.submit_batch_orders(
        &bind,
        &g,
        &batch,
        None,
        &ledger,
        &clock_at(BASE_TS + 60)?,
    ))?);

    let seen = okx_srv.finish()?;
    assert_eq!(seen.len(), 1);
    assert_eq!(ledger.claim_calls(), 1);
    assert_oauth_headers(&seen, "Bearer batch-bearer-tok");
    let rows: Vec<Value> = serde_json::from_slice(&seen.first().ok_or("missing batch")?.raw_body)?;
    assert_eq!(
        rows.first()
            .and_then(|r| r.get("clOrdId"))
            .and_then(Value::as_str),
        Some(okx_batch_row_cl_ord_id(&key, 0).as_str())
    );
    assert_eq!(
        rows.get(1)
            .and_then(|r| r.get("clOrdId"))
            .and_then(Value::as_str),
        Some(okx_batch_row_cl_ord_id(&key, 1).as_str())
    );
    Ok(())
}

#[test]
fn oauth_order_gate_blocks_non_active_states_with_zero_http_and_zero_claims() -> TestResult {
    let rt = runtime()?;
    let store = TestOAuthStore::new();
    let mgr = seed_active_oauth_connection(&rt, &store, "conn-blk", "tok-blk")?;
    let okx_srv = MockLoopback::start(Vec::new())?;
    let gate = OkxOAuthOrderGate::new(&okx_srv.origin, OkxBrokerCode::parse(TEST_BROKER_CODE)?)?;
    let ledger = CountingLedger::new();
    let sc = scope(Product::Linear, Mode::Paper);
    let pol = policy(&sc, "500000", BASE_TS + 10_000)?;
    let req = swap_req("BTC-USDT-SWAP", "1", "50000", None, None)?;
    let key = intent_key("BTC-USDT-SWAP", OrderSide::Buy, 10);
    let app = approval_single(&sc, &key, &req)?;
    let g = make_guard(&pol, &app, &key, &sc);
    let bind = OkxOAuthOrderBinding {
        connection_id: "conn-blk",
        manager: &mgr,
        store: &store,
        deadline: deadline()?,
    };

    for (st, expected) in [
        (
            OAuthConnectionState::RotationUnknown {
                reason: "tcp_lost".to_owned(),
            },
            "okx_oauth_blocked:rotation_unknown:tcp_lost",
        ),
        (
            OAuthConnectionState::ReconsentRequired {
                reason: "revoked".to_owned(),
            },
            "okx_oauth_blocked:reconsent_required:revoked",
        ),
        (
            OAuthConnectionState::Disconnected {
                reason: "user_disconnected".to_owned(),
            },
            "okx_oauth_blocked:disconnected:user_disconnected",
        ),
        (
            OAuthConnectionState::RefreshInProgress,
            "okx_oauth_blocked:refresh_in_progress:oauth_refresh_in_progress",
        ),
    ] {
        store.set_state("conn-blk", st);
        assert_eq!(
            rt.block_on(gate.submit_order(
                &bind,
                &g,
                &req,
                None,
                &ledger,
                &clock_at(BASE_TS + 10)?
            )),
            Err(OkxOrderError::PreSendRejected {
                reason: expected.to_owned()
            })
        );
    }
    assert_eq!(ledger.claim_calls(), 0);
    assert!(okx_srv.finish()?.is_empty());
    Ok(())
}

#[test]
fn oauth_order_gate_checks_policy_first_and_blocks_spot_config_get_when_blocked() -> TestResult {
    let rt = runtime()?;
    let store = TestOAuthStore::new();
    let mgr = seed_active_oauth_connection(&rt, &store, "conn-ord", "tok-ord")?;
    store.set_state(
        "conn-ord",
        OAuthConnectionState::RotationUnknown {
            reason: "lost".to_owned(),
        },
    );
    let okx_srv = MockLoopback::start(Vec::new())?;
    let gate = OkxOAuthOrderGate::new(&okx_srv.origin, OkxBrokerCode::parse(TEST_BROKER_CODE)?)?;
    let ledger = CountingLedger::new();
    let sc = scope(Product::Spot, Mode::Paper);
    let mut revoked_pol = policy(&sc, "500000", BASE_TS + 10_000)?;
    revoked_pol.revoked = true;
    let spot = crate::support::spot_req(
        OrderSide::Buy,
        quantus_connector::OkxOrderType::Limit,
        "1",
        Some("50000"),
        None,
        None,
    )?;
    let key = intent_key("BTC-USDT", OrderSide::Buy, 15);
    let app = approval_single(&sc, &key, &spot)?;
    let bind = OkxOAuthOrderBinding {
        connection_id: "conn-ord",
        manager: &mgr,
        store: &store,
        deadline: deadline()?,
    };
    assert_eq!(
        rt.block_on(gate.submit_order(
            &bind,
            &make_guard(&revoked_pol, &app, &key, &sc),
            &spot,
            None,
            &ledger,
            &clock_at(BASE_TS + 10)?,
        )),
        Err(OkxOrderError::PolicyRejected {
            reason: "policy_revoked".to_owned()
        })
    );
    let ok_pol = policy(&sc, "500000", BASE_TS + 10_000)?;
    assert_eq!(
        rt.block_on(gate.submit_order(
            &bind,
            &make_guard(&ok_pol, &app, &key, &sc),
            &spot,
            None,
            &ledger,
            &clock_at(BASE_TS + 10)?,
        )),
        Err(OkxOrderError::PreSendRejected {
            reason: "okx_oauth_blocked:rotation_unknown:lost".to_owned()
        })
    );
    assert_eq!(ledger.claim_calls(), 0);
    assert!(okx_srv.finish()?.is_empty());
    Ok(())
}
