use qb_types::{Currency, Money};
use quantus_connector::{
    ApprovalRecord, IntentKey, LedgerState, Mode, OkxCancelOrderRequest, OkxCancelSubmitOutcome,
    OkxOrderDispatchOutcome, OkxOrderError, OkxOrderSubmitOutcome, OkxOrderType, OkxSpotTgtCcy,
    OkxWriteGuard, OrderSide, PayloadFingerprint, PolicySnapshot, Product, Scope, Venue,
};

use crate::{
    ledger::{
        okx_cancel_approval, okx_intent, okx_order_approval, okx_policy, InMemoryOrderLedger,
    },
    server::{MockOkxOrderServer, ServerReply, TEST_BROKER_CODE},
    wire_tests::{
        api_client, deadline, fixed_clock, okx_scope, runtime, spot_order, swap_order, usdt,
    },
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn make_guard<'a>(
    policy: &'a PolicySnapshot,
    approval: &'a ApprovalRecord,
    intent_key: &'a IntentKey,
    scope: &'a Scope,
) -> OkxWriteGuard<'a> {
    OkxWriteGuard {
        policy,
        approval,
        intent_key,
        scope,
    }
}

#[test]
fn okx_gate_blocks_venue_policy_approval_and_scope_product_with_zero_http() -> TestResult {
    let clock = fixed_clock()?;
    let server = MockOkxOrderServer::start(Vec::new())?;
    let client = api_client(&server.origin, Some(TEST_BROKER_CODE))?;
    let ledger = InMemoryOrderLedger::new();
    let rt = runtime()?;

    let scope = okx_scope(Product::Linear, Mode::Paper);
    let base_policy = okx_policy(&scope, "50000", 3)?;
    let swap_req = swap_order(
        OkxOrderType::Limit,
        Some("40000"),
        false,
        Some("gate1"),
        Vec::new(),
    )?;
    let key = okx_intent(&scope.account_ref, "BTC-USDT-SWAP", OrderSide::Buy, 1);
    let base_app = okx_order_approval(&scope, &key, &swap_req, 3)?;

    let mut binance_policy = base_policy.clone();
    binance_policy.venue = Venue::Binance;
    let mut revoked_policy = base_policy.clone();
    revoked_policy.revoked = true;
    let mut low_limit = base_policy.clone();
    low_limit.max_notional = usdt("39999.99")?;
    for (pol, expected) in [
        (&binance_policy, "policy_venue_mismatch"),
        (&revoked_policy, "policy_revoked"),
        (&low_limit, "policy_notional_limit_exceeded"),
    ] {
        let g = make_guard(pol, &base_app, &key, &scope);
        assert_eq!(
            rt.block_on(client.submit_order(&g, &swap_req, None, &ledger, &clock, deadline()?)),
            Err(OkxOrderError::PolicyRejected {
                reason: expected.to_owned()
            })
        );
    }

    let mut bad_fp = base_app.clone();
    bad_fp.fingerprint = PayloadFingerprint::parse_hex("0".repeat(64))?;
    let g_app = make_guard(&base_policy, &bad_fp, &key, &scope);
    assert_eq!(
        rt.block_on(client.submit_order(&g_app, &swap_req, None, &ledger, &clock, deadline()?)),
        Err(OkxOrderError::ApprovalRejected {
            reason: "approval_fingerprint_mismatch".to_owned()
        })
    );

    let spot_scope = okx_scope(Product::Spot, Mode::Paper);
    let spot_policy = okx_policy(&spot_scope, "50000", 3)?;
    let g_mismatch = make_guard(&spot_policy, &base_app, &key, &spot_scope);
    assert_eq!(
        rt.block_on(client.submit_order(
            &g_mismatch,
            &swap_req,
            None,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(OkxOrderError::PreSendRejected {
            reason: "okx_scope_product_mismatch".to_owned()
        })
    );
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn okx_gate_blocks_quote_market_currency_and_cancel_product_mismatch_zero_http() -> TestResult {
    let clock = fixed_clock()?;
    let server = MockOkxOrderServer::start(Vec::new())?;
    let client = api_client(&server.origin, Some(TEST_BROKER_CODE))?;
    let ledger = InMemoryOrderLedger::new();
    let rt = runtime()?;

    let spot_scope = okx_scope(Product::Spot, Mode::Paper);
    let spot_policy = okx_policy(&spot_scope, "50000", 3)?;
    let spot_mkt = spot_order(
        OrderSide::Buy,
        OkxOrderType::Market,
        "60000",
        None,
        Some(OkxSpotTgtCcy::QuoteCcy),
        "mkt1",
    )?;
    let spot_key = okx_intent(&spot_scope.account_ref, "BTC-USDT", OrderSide::Buy, 2);
    let spot_app = okx_order_approval(&spot_scope, &spot_key, &spot_mkt, 3)?;
    let mut krw_policy = spot_policy.clone();
    krw_policy.max_notional = Money::parse("100000", Currency::new("KRW")?)?;
    for (pol, expected) in [
        (&spot_policy, "policy_notional_limit_exceeded"),
        (&krw_policy, "policy_notional_currency_mismatch"),
    ] {
        let g = make_guard(pol, &spot_app, &spot_key, &spot_scope);
        assert_eq!(
            rt.block_on(client.submit_order(&g, &spot_mkt, None, &ledger, &clock, deadline()?)),
            Err(OkxOrderError::PolicyRejected {
                reason: expected.to_owned()
            })
        );
    }

    let cancel_swap = OkxCancelOrderRequest {
        inst_id: "BTC-USDT-SWAP".to_owned(),
        ord_id: Some("ord-1".to_owned()),
        cl_ord_id: None,
    };
    let cancel_app = okx_cancel_approval(&spot_scope, &spot_key, &cancel_swap, 3)?;
    let g_cancel = make_guard(&spot_policy, &cancel_app, &spot_key, &spot_scope);
    assert_eq!(
        rt.block_on(client.cancel_order(&g_cancel, &cancel_swap, &ledger, &clock, deadline()?)),
        Err(OkxOrderError::PreSendRejected {
            reason: "okx_scope_product_mismatch".to_owned()
        })
    );
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn okx_gate_enforces_idempotency_conflict_and_ledger_guards() -> TestResult {
    let clock = fixed_clock()?;
    let server = MockOkxOrderServer::start(vec![ServerReply::DropTcp])?;
    let client = api_client(&server.origin, Some(TEST_BROKER_CODE))?;
    let ledger = InMemoryOrderLedger::new();
    ledger.set_account_generation("acct-okx-01", 5);
    let rt = runtime()?;

    let scope = okx_scope(Product::Linear, Mode::Paper);
    let policy = okx_policy(&scope, "100000", 5)?;
    let req = swap_order(
        OkxOrderType::Limit,
        Some("40000"),
        false,
        Some("idem1"),
        Vec::new(),
    )?;
    let key = okx_intent(&scope.account_ref, "BTC-USDT-SWAP", OrderSide::Buy, 10);
    let app = okx_order_approval(&scope, &key, &req, 5)?;
    let guard = make_guard(&policy, &app, &key, &scope);

    let first =
        rt.block_on(client.submit_order(&guard, &req, None, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        first,
        OkxOrderSubmitOutcome::Dispatched {
            attempt_id: 1,
            outcome: OkxOrderDispatchOutcome::Unknown { ref reason },
            record: Some(ref rec),
            ..
        } if reason == "http_transport_error" && matches!(rec.state, LedgerState::Unknown { .. })
    ));

    let retry =
        rt.block_on(client.submit_order(&guard, &req, None, &ledger, &clock, deadline()?))?;
    assert!(matches!(
        retry,
        OkxOrderSubmitOutcome::AlreadyRecorded { ref record }
            if record.attempt_id == 1 && matches!(record.state, LedgerState::Unknown { .. })
    ));

    let changed_req = swap_order(
        OkxOrderType::Limit,
        Some("40500"),
        false,
        Some("idem1"),
        Vec::new(),
    )?;
    let changed_app = okx_order_approval(&scope, &key, &changed_req, 5)?;
    let changed_guard = make_guard(&policy, &changed_app, &key, &scope);
    assert!(matches!(
        rt.block_on(client.submit_order(
            &changed_guard,
            &changed_req,
            None,
            &ledger,
            &clock,
            deadline()?
        )),
        Err(OkxOrderError::Conflict(_))
    ));

    let key2 = okx_intent(&scope.account_ref, "BTC-USDT-SWAP", OrderSide::Buy, 11);
    let app2 = okx_order_approval(&scope, &key2, &req, 5)?;
    let g2 = make_guard(&policy, &app2, &key2, &scope);
    ledger.inject_next_claim_failure("db_claim_down");
    assert_eq!(
        rt.block_on(client.submit_order(&g2, &req, None, &ledger, &clock, deadline()?)),
        Err(OkxOrderError::LedgerUnavailable {
            reason: "db_claim_down".to_owned()
        })
    );

    let stale_pol = okx_policy(&scope, "100000", 4)?;
    let stale_app = okx_order_approval(&scope, &key2, &req, 4)?;
    let g_stale = make_guard(&stale_pol, &stale_app, &key2, &scope);
    assert_eq!(
        rt.block_on(client.submit_order(&g_stale, &req, None, &ledger, &clock, deadline()?)),
        Err(OkxOrderError::PolicyRejected {
            reason: "ledger_generation_mismatch_expected_5_actual_4".to_owned()
        })
    );
    assert_eq!(server.finish()?.len(), 1);
    Ok(())
}

#[test]
fn okx_gate_preserves_post_claim_dispatched_and_cancel_idempotency() -> TestResult {
    let clock = fixed_clock()?;
    let server = MockOkxOrderServer::start(vec![
        ServerReply::Json {
            status: 200,
            body: r#"{"code":"0","msg":"","data":[{"ordId":"ord-rec-fail","clOrdId":"recfail1","sCode":"0","sMsg":""}]}"#.to_owned(),
        },
        ServerReply::Json {
            status: 200,
            body: r#"{"code":"0","msg":"","data":[{"ordId":"ord-c1","clOrdId":"c1","sCode":"0","sMsg":""}]}"#.to_owned(),
        },
    ])?;
    let client = api_client(&server.origin, Some(TEST_BROKER_CODE))?;
    let ledger = InMemoryOrderLedger::new();
    let rt = runtime()?;
    let scope = okx_scope(Product::Linear, Mode::Paper);
    let policy = okx_policy(&scope, "100000", 5)?;

    let rf_req = swap_order(
        OkxOrderType::Limit,
        Some("40000"),
        false,
        Some("recfail1"),
        Vec::new(),
    )?;
    let rf_key = okx_intent(&scope.account_ref, "BTC-USDT-SWAP", OrderSide::Buy, 12);
    let rf_app = okx_order_approval(&scope, &rf_key, &rf_req, 5)?;
    let rf_guard = make_guard(&policy, &rf_app, &rf_key, &scope);
    ledger.inject_next_record_failure("db_record_timeout");
    assert!(matches!(
        rt.block_on(client.submit_order(&rf_guard, &rf_req, None, &ledger, &clock, deadline()?))?,
        OkxOrderSubmitOutcome::Dispatched { record: None, .. }
    ));
    assert!(matches!(
        ledger.snapshot(&rf_key).map(|r| r.state),
        Some(LedgerState::Sending)
    ));

    let cancel_req = OkxCancelOrderRequest {
        inst_id: "BTC-USDT-SWAP".to_owned(),
        ord_id: Some("ord-c1".to_owned()),
        cl_ord_id: Some("c1".to_owned()),
    };
    let c_key = okx_intent(&scope.account_ref, "BTC-USDT-SWAP", OrderSide::Buy, 13);
    let c_app = okx_cancel_approval(&scope, &c_key, &cancel_req, 5)?;
    let c_guard = make_guard(&policy, &c_app, &c_key, &scope);
    assert!(matches!(
        rt.block_on(client.cancel_order(&c_guard, &cancel_req, &ledger, &clock, deadline()?))?,
        OkxCancelSubmitOutcome::Dispatched { .. }
    ));
    assert!(matches!(
        rt.block_on(client.cancel_order(&c_guard, &cancel_req, &ledger, &clock, deadline()?))?,
        OkxCancelSubmitOutcome::AlreadyRecorded { .. }
    ));
    assert_eq!(server.finish()?.len(), 2);
    Ok(())
}
