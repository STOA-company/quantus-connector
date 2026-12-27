use quantus_connector::{
    Mode, OkxBrokerCode, OkxCancelOrderRequest, OkxOAuthOrderBinding, OkxOAuthOrderGate,
    OkxOrderError, OrderSide, Product, OKX_OAUTH_ACCESS_TTL_SECS, OKX_OAUTH_REFRESH_TTL_SECS,
};

use crate::{
    ledger::CountingLedger,
    oauth_gate_tests::seed_active_oauth_connection,
    oauth_store::TestOAuthStore,
    support::{
        approval_batch, approval_cancel, approval_single, clock_at, deadline, intent_key,
        make_guard, policy, runtime, scope, swap_req, MockLoopback, TestResult, BASE_TS,
        TEST_BROKER_CODE,
    },
};

#[test]
fn oauth_order_gate_blocks_expired_tokens_and_missing_connection_zero_http_zero_claims(
) -> TestResult {
    let rt = runtime()?;
    let store = TestOAuthStore::new();
    let mgr = seed_active_oauth_connection(&rt, &store, "conn-exp", "tok-exp")?;
    let okx_srv = MockLoopback::start(Vec::new())?;
    let gate = OkxOAuthOrderGate::new(&okx_srv.origin, OkxBrokerCode::parse(TEST_BROKER_CODE)?)?;
    let ledger = CountingLedger::new();
    let sc = scope(Product::Linear, Mode::Paper);
    let pol = policy(&sc, "500000", BASE_TS + OKX_OAUTH_REFRESH_TTL_SECS + 10_000)?;
    let req = swap_req("BTC-USDT-SWAP", "1", "50000", None, None)?;
    let key = intent_key("BTC-USDT-SWAP", OrderSide::Buy, 11);
    let app = approval_single(&sc, &key, &req)?;
    let g = make_guard(&pol, &app, &key, &sc);
    let bind = OkxOAuthOrderBinding {
        connection_id: "conn-exp",
        manager: &mgr,
        store: &store,
        deadline: deadline()?,
    };

    assert_eq!(
        rt.block_on(gate.submit_order(
            &bind,
            &g,
            &req,
            None,
            &ledger,
            &clock_at(BASE_TS + OKX_OAUTH_ACCESS_TTL_SECS)?,
        )),
        Err(OkxOrderError::PreSendRejected {
            reason: "okx_oauth_blocked:active:access_token_expired_refresh_required".to_owned()
        })
    );
    assert_eq!(
        rt.block_on(gate.submit_order(
            &bind,
            &g,
            &req,
            None,
            &ledger,
            &clock_at(BASE_TS + OKX_OAUTH_REFRESH_TTL_SECS)?,
        )),
        Err(OkxOrderError::PreSendRejected {
            reason: "okx_oauth_blocked:reconsent_required:refresh_token_expired".to_owned()
        })
    );

    let missing_bind = OkxOAuthOrderBinding {
        connection_id: "conn-missing",
        manager: &mgr,
        store: &store,
        deadline: deadline()?,
    };
    let cancel = OkxCancelOrderRequest {
        inst_id: "BTC-USDT-SWAP".to_owned(),
        ord_id: Some("ord-x".to_owned()),
        cl_ord_id: None,
    };
    let app_c = approval_cancel(&sc, &key, &cancel)?;
    let gc = make_guard(&pol, &app_c, &key, &sc);
    assert_eq!(
        rt.block_on(gate.cancel_order(
            &missing_bind,
            &gc,
            &cancel,
            &ledger,
            &clock_at(BASE_TS + 10)?
        )),
        Err(OkxOrderError::PreSendRejected {
            reason: "okx_oauth_blocked:connection_not_found".to_owned()
        })
    );
    assert_eq!(ledger.claim_calls(), 0);
    assert!(okx_srv.finish()?.is_empty());
    Ok(())
}

fn assert_all_three_ops_blocked(
    rt: &tokio::runtime::Runtime,
    gate: &OkxOAuthOrderGate,
    bind: &OkxOAuthOrderBinding<'_, TestOAuthStore>,
    ledger: &CountingLedger,
    expected_reason: &str,
) -> TestResult {
    let sc = scope(Product::Linear, Mode::Paper);
    let pol = policy(&sc, "500000", BASE_TS + 10_000)?;
    let clock = clock_at(BASE_TS + 60)?;
    let expected = Some(OkxOrderError::PreSendRejected {
        reason: expected_reason.to_owned(),
    });

    let single = swap_req("BTC-USDT-SWAP", "1", "50000", None, None)?;
    let k_single = intent_key("BTC-USDT-SWAP", OrderSide::Buy, 30);
    let a_single = approval_single(&sc, &k_single, &single)?;
    assert_eq!(
        rt.block_on(gate.submit_order(
            bind,
            &make_guard(&pol, &a_single, &k_single, &sc),
            &single,
            None,
            ledger,
            &clock,
        ))
        .err(),
        expected
    );

    let batch = [
        swap_req("BTC-USDT-SWAP", "1", "50000", None, None)?,
        swap_req("BTC-USDT-SWAP", "1", "50100", None, None)?,
    ];
    let k_batch = intent_key("BTC-USDT-SWAP", OrderSide::Buy, 31);
    let a_batch = approval_batch(&sc, &k_batch, &batch)?;
    assert_eq!(
        rt.block_on(gate.submit_batch_orders(
            bind,
            &make_guard(&pol, &a_batch, &k_batch, &sc),
            &batch,
            None,
            ledger,
            &clock,
        ))
        .err(),
        expected
    );

    let cancel = OkxCancelOrderRequest {
        inst_id: "BTC-USDT-SWAP".to_owned(),
        ord_id: Some("ord-cross-acct".to_owned()),
        cl_ord_id: None,
    };
    let k_cancel = intent_key("BTC-USDT-SWAP", OrderSide::Buy, 32);
    let a_cancel = approval_cancel(&sc, &k_cancel, &cancel)?;
    assert_eq!(
        rt.block_on(gate.cancel_order(
            bind,
            &make_guard(&pol, &a_cancel, &k_cancel, &sc),
            &cancel,
            ledger,
            &clock,
        ))
        .err(),
        expected
    );
    Ok(())
}

#[test]
fn oauth_order_gate_blocks_account_mismatch_unbound_and_mode_mismatch_zero_http_zero_claims(
) -> TestResult {
    let rt = runtime()?;
    let store = TestOAuthStore::new();
    let mgr = seed_active_oauth_connection(&rt, &store, "conn-other-acct", "tok-other")?;
    let okx_srv = MockLoopback::start(Vec::new())?;
    let gate = OkxOAuthOrderGate::new(&okx_srv.origin, OkxBrokerCode::parse(TEST_BROKER_CODE)?)?;
    let ledger = CountingLedger::new();
    let bind = OkxOAuthOrderBinding {
        connection_id: "conn-other-acct",
        manager: &mgr,
        store: &store,
        deadline: deadline()?,
    };

    // 1) Connection belongs to a different account -> blocked on single, batch, and cancel.
    store.bind_account("conn-other-acct", Some("acct-foreign-99"));
    assert_all_three_ops_blocked(
        &rt,
        &gate,
        &bind,
        &ledger,
        "okx_oauth_blocked:active:oauth_account_mismatch",
    )?;

    // 2) Connection has no bound account_ref (None) -> fail-closed blocked.
    store.bind_account("conn-other-acct", None);
    assert_all_three_ops_blocked(
        &rt,
        &gate,
        &bind,
        &ledger,
        "okx_oauth_blocked:active:oauth_account_unbound",
    )?;

    // 3) Connection matches account_ref but environment differs (Demo vs Paper) -> blocked.
    store.bind_account("conn-other-acct", Some("acct-prod-01"));
    store.set_environment("conn-other-acct", Mode::Demo);
    assert_all_three_ops_blocked(
        &rt,
        &gate,
        &bind,
        &ledger,
        "okx_oauth_blocked:active:oauth_mode_mismatch",
    )?;

    assert_eq!(ledger.claim_calls(), 0);
    assert!(okx_srv.finish()?.is_empty());
    Ok(())
}
