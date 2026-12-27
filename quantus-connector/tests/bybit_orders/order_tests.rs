use quantus_connector::{
    BybitMarketUnit, BybitNewOrderRequest, BybitOrderDispatchOutcome, BybitOrderError,
    BybitOrderSubmitOutcome, BybitWriteGuard, LedgerState, Mode, OrderSide, Product,
};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    ledger::{
        build_client, deadline, fixed_clock, intent, order_approval, policy, runtime, scope,
        TestLedger, TestResult,
    },
    server::{json_ok, MockBybitOrderServer, TEST_REFERER},
};

fn submit_with_policy(
    client: &quantus_connector::BybitOrderClient,
    ledger: &TestLedger,
    sc: &quantus_connector::Scope,
    pol: &quantus_connector::PolicySnapshot,
    req: &BybitNewOrderRequest,
    leg_seq: u32,
) -> Result<Result<BybitOrderSubmitOutcome, BybitOrderError>, Box<dyn std::error::Error>> {
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let key = intent(&sc.account_ref, &req.symbol, req.side, leg_seq);
    let appr = order_approval(sc, &key, req, pol.generation)?;
    let guard = BybitWriteGuard {
        policy: pol,
        approval: &appr,
        intent_key: &key,
        scope: sc,
    };
    Ok(rt.block_on(client.submit_order(&guard, req, ledger, &clock, deadline()?)))
}

#[test]
fn spot_limit_auto_binds_order_link_id_and_verifies_raw_body_hmac() -> TestResult {
    let server = MockBybitOrderServer::start(vec![json_ok(
        r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"ord-spot-1"}}"#,
    )])?;
    let client = build_client(&server.origin)?;
    let ledger = TestLedger::new();
    let sc = scope(Product::Spot, Mode::Demo);
    let pol = policy(&sc, "1000", 1)?;
    let key = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, 1);
    let expected_link = key.client_order_id();
    let req = BybitNewOrderRequest::limit(
        "BTC/USDT",
        OrderSide::Buy,
        Decimal::from_str_exact("0.01")?,
        Decimal::from_str_exact("50000")?,
    );

    let outcome = submit_with_policy(&client, &ledger, &sc, &pol, &req, 1)??;
    match outcome {
        BybitOrderSubmitOutcome::Dispatched {
            client_order_id,
            outcome:
                BybitOrderDispatchOutcome::Accepted {
                    order_id,
                    order_link_id,
                },
            record: Some(rec),
            ..
        } => {
            assert_eq!(order_id, "ord-spot-1");
            assert_eq!(order_link_id, expected_link);
            assert_eq!(client_order_id, expected_link);
            assert_eq!(rec.client_order_id, expected_link);
            assert!(matches!(rec.state, LedgerState::Accepted { .. }));
        }
        other @ (BybitOrderSubmitOutcome::Dispatched { .. }
        | BybitOrderSubmitOutcome::AlreadyRecorded { .. }) => {
            return Err(format!("unexpected submit outcome: {other:?}").into());
        }
    }

    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 1);
    let captured = reqs.first().ok_or("missing captured req")?;
    assert_eq!(captured.path, "/v5/order/create");
    assert!(captured.sig_valid);
    assert_eq!(captured.header("referer"), Some(TEST_REFERER));
    let wire: Value = serde_json::from_slice(&captured.raw_body)?;
    assert_eq!(wire.get("category").and_then(Value::as_str), Some("spot"));
    assert_eq!(wire.get("symbol").and_then(Value::as_str), Some("BTCUSDT"));
    assert_eq!(
        wire.get("orderLinkId").and_then(Value::as_str),
        Some(expected_link.as_str())
    );
    Ok(())
}

#[test]
fn spot_market_units_and_reference_price_notional_gates() -> TestResult {
    let server = MockBybitOrderServer::start(vec![
        json_ok(r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"ord-q-1"}}"#),
        json_ok(r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"ord-b-1"}}"#),
    ])?;
    let client = build_client(&server.origin)?;
    let ledger = TestLedger::new();
    let sc = scope(Product::Spot, Mode::Demo);
    let pol = policy(&sc, "500", 1)?;

    let req_q =
        BybitNewOrderRequest::market("BTC/USDT", OrderSide::Buy, Decimal::from_str_exact("500")?);
    assert!(matches!(
        submit_with_policy(&client, &ledger, &sc, &pol, &req_q, 1)??,
        BybitOrderSubmitOutcome::Dispatched {
            outcome: BybitOrderDispatchOutcome::Accepted { .. },
            ..
        }
    ));

    let req_missing_ref = BybitNewOrderRequest::market(
        "BTC/USDT",
        OrderSide::Sell,
        Decimal::from_str_exact("0.01")?,
    );
    assert!(matches!(
        submit_with_policy(&client, &ledger, &sc, &pol, &req_missing_ref, 2)?,
        Err(BybitOrderError::PolicyRejected { .. })
    ));

    let req_over =
        BybitNewOrderRequest::market("BTC/USDT", OrderSide::Buy, Decimal::from_str_exact("0.02")?)
            .with_market_unit(BybitMarketUnit::BaseCoin)
            .with_market_reference_price(Decimal::from_str_exact("30000")?);
    assert!(matches!(
        submit_with_policy(&client, &ledger, &sc, &pol, &req_over, 3)?,
        Err(BybitOrderError::PolicyRejected { ref reason }) if reason == "policy_notional_limit_exceeded"
    ));

    let req_ok =
        BybitNewOrderRequest::market("BTC/USDT", OrderSide::Buy, Decimal::from_str_exact("0.01")?)
            .with_market_unit(BybitMarketUnit::BaseCoin)
            .with_market_reference_price(Decimal::from_str_exact("45000")?);
    assert!(matches!(
        submit_with_policy(&client, &ledger, &sc, &pol, &req_ok, 4)??,
        BybitOrderSubmitOutcome::Dispatched {
            outcome: BybitOrderDispatchOutcome::Accepted { .. },
            ..
        }
    ));

    assert_eq!(ledger.claim_calls(), 2);
    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 2);
    let wire_q: Value = serde_json::from_slice(&reqs.first().ok_or("missing q")?.raw_body)?;
    assert_eq!(
        wire_q.get("marketUnit").and_then(Value::as_str),
        Some("quoteCoin")
    );
    let wire_b: Value = serde_json::from_slice(&reqs.get(1).ok_or("missing b")?.raw_body)?;
    assert_eq!(
        wire_b.get("marketUnit").and_then(Value::as_str),
        Some("baseCoin")
    );
    assert!(wire_b.get("market_reference_price").is_none());
    assert!(wire_b.get("marketReferencePrice").is_none());
    Ok(())
}

#[test]
fn linear_reduce_only_and_spot_rejection() -> TestResult {
    let server = MockBybitOrderServer::start(vec![json_ok(
        r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"ord-lin-ro"}}"#,
    )])?;
    let client = build_client(&server.origin)?;
    let ledger = TestLedger::new();
    let sc_spot = scope(Product::Spot, Mode::Demo);
    let pol_spot = policy(&sc_spot, "1000", 1)?;
    let req_ro_spot = BybitNewOrderRequest::limit(
        "BTC/USDT",
        OrderSide::Sell,
        Decimal::from_str_exact("0.01")?,
        Decimal::from_str_exact("50000")?,
    )
    .with_reduce_only(true);
    assert!(matches!(
        submit_with_policy(&client, &ledger, &sc_spot, &pol_spot, &req_ro_spot, 1)?,
        Err(BybitOrderError::PreSendRejected { ref reason }) if reason == "bybit_reduce_only_requires_linear"
    ));

    let sc_lin = scope(Product::Linear, Mode::Demo);
    let pol_lin = policy(&sc_lin, "2000", 1)?;
    let req_ro = BybitNewOrderRequest::limit(
        "BTC/USDT:USDT",
        OrderSide::Sell,
        Decimal::from_str_exact("0.02")?,
        Decimal::from_str_exact("61000")?,
    )
    .with_reduce_only(true);
    assert!(matches!(
        submit_with_policy(&client, &ledger, &sc_lin, &pol_lin, &req_ro, 2)??,
        BybitOrderSubmitOutcome::Dispatched {
            outcome: BybitOrderDispatchOutcome::Accepted { .. },
            ..
        }
    ));

    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 1);
    let first = reqs.first().ok_or("missing ro")?;
    assert!(first.sig_valid);
    let wire_ro: Value = serde_json::from_slice(&first.raw_body)?;
    assert_eq!(
        wire_ro.get("reduceOnly").and_then(Value::as_bool),
        Some(true)
    );
    Ok(())
}

#[test]
fn linear_partial_tpsl_constraints_and_wire_shape() -> TestResult {
    let server = MockBybitOrderServer::start(vec![json_ok(
        r#"{"retCode":0,"retMsg":"OK","result":{"orderId":"ord-lin-tpsl"}}"#,
    )])?;
    let client = build_client(&server.origin)?;
    let ledger = TestLedger::new();
    let sc_lin = scope(Product::Linear, Mode::Demo);
    let pol_lin = policy(&sc_lin, "2000", 1)?;

    let req_bad_tpsl = BybitNewOrderRequest::limit(
        "BTC/USDT:USDT",
        OrderSide::Sell,
        Decimal::from_str_exact("0.01")?,
        Decimal::from_str_exact("60000")?,
    )
    .with_reduce_only(true)
    .with_tp_px(Decimal::from_str_exact("55000")?);
    assert!(matches!(
        submit_with_policy(&client, &ledger, &sc_lin, &pol_lin, &req_bad_tpsl, 1)?,
        Err(BybitOrderError::PreSendRejected { ref reason }) if reason == "bybit_attached_tpsl_forbids_reduce_only"
    ));

    let req_tpsl = BybitNewOrderRequest::limit(
        "BTC/USDT:USDT",
        OrderSide::Buy,
        Decimal::from_str_exact("0.02")?,
        Decimal::from_str_exact("60000")?,
    )
    .with_tp_px(Decimal::from_str_exact("65000")?)
    .with_sl_px(Decimal::from_str_exact("58000")?)
    .with_order_link_id("q-lin-entry_01");
    assert!(matches!(
        submit_with_policy(&client, &ledger, &sc_lin, &pol_lin, &req_tpsl, 2)??,
        BybitOrderSubmitOutcome::Dispatched {
            outcome: BybitOrderDispatchOutcome::Accepted { .. },
            ..
        }
    ));

    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 1);
    let first = reqs.first().ok_or("missing tpsl")?;
    assert!(first.sig_valid);
    let wire_tpsl: Value = serde_json::from_slice(&first.raw_body)?;
    assert_eq!(
        wire_tpsl.get("tpslMode").and_then(Value::as_str),
        Some("Partial")
    );
    assert_eq!(
        wire_tpsl.get("tpTriggerBy").and_then(Value::as_str),
        Some("LastPrice")
    );
    assert_eq!(
        wire_tpsl.get("slTriggerBy").and_then(Value::as_str),
        Some("LastPrice")
    );
    assert_eq!(
        wire_tpsl.get("takeProfit").and_then(Value::as_str),
        Some("65000")
    );
    assert_eq!(
        wire_tpsl.get("stopLoss").and_then(Value::as_str),
        Some("58000")
    );
    assert_eq!(
        wire_tpsl.get("tpOrderType").and_then(Value::as_str),
        Some("Market")
    );
    assert_eq!(
        wire_tpsl.get("slOrderType").and_then(Value::as_str),
        Some("Market")
    );
    Ok(())
}

#[test]
fn live_mode_revoked_policy_fingerprint_mismatch_and_claim_failure_send_zero_http() -> TestResult {
    let server = MockBybitOrderServer::start(vec![])?;
    let client = build_client(&server.origin)?;
    let ledger = TestLedger::new();
    let rt = runtime()?;
    let clock = fixed_clock()?;

    let sc_live = scope(Product::Linear, Mode::Live);
    let pol_live = policy(&sc_live, "1000", 1)?;
    let req_live = BybitNewOrderRequest::limit(
        "BTC/USDT:USDT",
        OrderSide::Buy,
        Decimal::from_str_exact("0.01")?,
        Decimal::from_str_exact("50000")?,
    );
    assert!(matches!(
        submit_with_policy(&client, &ledger, &sc_live, &pol_live, &req_live, 1)?,
        Err(BybitOrderError::PolicyRejected { ref reason }) if reason == "bybit_live_mode_forbidden"
    ));

    let sc = scope(Product::Spot, Mode::Demo);
    let key = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, 2);
    let req = BybitNewOrderRequest::limit(
        "BTC/USDT",
        OrderSide::Buy,
        Decimal::from_str_exact("0.01")?,
        Decimal::from_str_exact("50000")?,
    );
    let mut revoked_pol = policy(&sc, "1000", 1)?;
    revoked_pol.revoked = true;
    assert!(matches!(
        submit_with_policy(&client, &ledger, &sc, &revoked_pol, &req, 2)?,
        Err(BybitOrderError::PolicyRejected { ref reason }) if reason == "policy_revoked"
    ));

    let active_pol = policy(&sc, "1000", 1)?;
    let appr = order_approval(&sc, &key, &req, 1)?;
    let mutated_req = BybitNewOrderRequest::limit(
        "BTC/USDT",
        OrderSide::Buy,
        Decimal::from_str_exact("0.01")?,
        Decimal::from_str_exact("50001")?,
    );
    let guard_mismatch = BybitWriteGuard {
        policy: &active_pol,
        approval: &appr,
        intent_key: &key,
        scope: &sc,
    };
    assert!(matches!(
        rt.block_on(client.submit_order(&guard_mismatch, &mutated_req, &ledger, &clock, deadline()?)),
        Err(BybitOrderError::ApprovalRejected { ref reason }) if reason == "approval_fingerprint_mismatch"
    ));

    ledger.inject_next_claim_failure("db_write_timeout");
    assert!(matches!(
        submit_with_policy(&client, &ledger, &sc, &active_pol, &req, 2)?,
        Err(BybitOrderError::LedgerUnavailable { ref reason }) if reason == "db_write_timeout"
    ));

    let reqs = server.finish()?;
    assert!(reqs.is_empty());
    Ok(())
}
