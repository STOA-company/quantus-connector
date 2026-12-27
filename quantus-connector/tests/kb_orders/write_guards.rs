//! Guarded writes must reject outside the authorized mock order contract with zero HTTP.
use quantus_connector::{
    kb_order_fingerprint, CancelLedgerPort, KbCancelOrderRequest, KbConfig, KbNewOrderRequest,
    KbOrderClient, KbOrderError, KbWriteGuard, Market, Mode, OrderSide,
};

use crate::server::pg_ledger::PgFaithfulTestLedger;
use crate::server::{
    approval, clock, creds, deadline, intent_key, kr_write_cfg, policy, price, qty, runtime, scope,
    MockKbOrderServer, TestResult, TEST_ACCOUNT,
};

#[test]
fn prod_live_dry_run_and_market_order_reject_zero_http() -> TestResult {
    let (rt, (clk, now), dl) = (runtime()?, clock()?, deadline()?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;

    assert!(matches!(
        KbOrderClient::new(KbConfig::prod(TEST_ACCOUNT, creds())),
        Err(KbOrderError::PreSendRejected { ref reason }) if reason == "kb_live_mode_forbidden"
    ));

    let srv = MockKbOrderServer::start(Vec::new())?;
    let sc_kr = scope(Market::Kr, Mode::Demo);
    let key = intent_key("005930", OrderSide::Buy, 1);
    let req = KbNewOrderRequest::limit("005930", OrderSide::Buy, qty("1")?, price("70000", "KRW")?);
    let fp = kb_order_fingerprint(&sc_kr, &key, &req, None)?;
    let pol = policy(Market::Kr, Mode::Demo, 1, now)?;
    let appr = approval(&key, fp, 1, now);
    let guard = KbWriteGuard {
        policy: &pol,
        approval: &appr,
        intent_key: &key,
        scope: &sc_kr,
    };

    let dry_client = KbOrderClient::new(KbConfig::mock(&srv.origin, TEST_ACCOUNT, creds()))?;
    assert!(matches!(
        rt.block_on(dry_client.submit_order(&guard, &req, &ledger, &clk, dl)),
        Err(KbOrderError::PreSendRejected { ref reason }) if reason == "kb_dry_run_active"
    ));

    let client = KbOrderClient::new(kr_write_cfg(&srv.origin))?;
    assert!(matches!(
        KbOrderClient::new(kr_write_cfg("http://192.0.2.1:18080")),
        Err(KbOrderError::PreSendRejected { ref reason }) if reason == "kb_live_mode_forbidden"
    ));
    let live_sc = scope(Market::Kr, Mode::Live);
    let live_guard = KbWriteGuard {
        scope: &live_sc,
        ..guard
    };
    assert!(matches!(
        rt.block_on(client.submit_order(&live_guard, &req, &ledger, &clk, dl)),
        Err(KbOrderError::PreSendRejected { ref reason }) if reason == "kb_live_mode_forbidden"
    ));
    let parent = intent_key("005930", OrderSide::Buy, 2);
    let cancel = KbCancelOrderRequest::new(parent, "005930", "0008901", qty("1")?);
    assert!(matches!(
        rt.block_on(client.cancel_order(&live_guard, &cancel, &ledger, &clk, dl)),
        Err(KbOrderError::PreSendRejected { ref reason }) if reason == "kb_live_mode_forbidden"
    ));
    let wrong_account = quantus_connector::Scope {
        account_ref: "unbound-account".to_owned(),
        ..sc_kr.clone()
    };
    let mismatched = KbWriteGuard {
        scope: &wrong_account,
        ..guard
    };
    assert!(matches!(
        rt.block_on(client.submit_order(&mismatched, &req, &ledger, &clk, dl)),
        Err(KbOrderError::PreSendRejected { ref reason }) if reason == "kb_account_binding_mismatch"
    ));
    assert!(matches!(
        rt.block_on(client.cancel_order(&mismatched, &cancel, &ledger, &clk, dl)),
        Err(KbOrderError::PreSendRejected { ref reason }) if reason == "kb_account_binding_mismatch"
    ));

    let mkt_req = KbNewOrderRequest::market("005930", OrderSide::Buy, qty("1")?);
    assert!(matches!(
        rt.block_on(client.submit_order(&guard, &mkt_req, &ledger, &clk, dl)),
        Err(KbOrderError::PreSendRejected { ref reason }) if reason == "kb_market_order_not_supported"
    ));
    assert_eq!(ledger.claim_calls(), 0);
    assert!(rt.block_on(ledger.load_cancel_link(&key))?.is_none());
    assert!(srv.finish()?.is_empty());
    Ok(())
}

#[test]
fn official_xlsx_length_precision_and_newline_limits_reject_zero_http() -> TestResult {
    let (rt, (clk, now), dl) = (runtime()?, clock()?, deadline()?);
    let ledger = PgFaithfulTestLedger::new();
    ledger.set_account_generation(TEST_ACCOUNT, 1)?;
    let srv = MockKbOrderServer::start(Vec::new())?;
    let client = KbOrderClient::new(kr_write_cfg(&srv.origin))?;
    let sc_kr = scope(Market::Kr, Mode::Demo);
    let key = intent_key("005930", OrderSide::Buy, 1);
    let pol = policy(Market::Kr, Mode::Demo, 1, now)?;
    let ok_req =
        KbNewOrderRequest::limit("005930", OrderSide::Buy, qty("1")?, price("70000", "KRW")?);
    let appr = approval(
        &key,
        kb_order_fingerprint(&sc_kr, &key, &ok_req, None)?,
        1,
        now,
    );
    let guard = KbWriteGuard {
        policy: &pol,
        approval: &appr,
        intent_key: &key,
        scope: &sc_kr,
    };

    let cases = [
        (
            "005930",
            "1",
            "70000.5",
            "kb_limit_price_precision_exceeded",
        ),
        (
            "005930",
            "1",
            "1000000000",
            "kb_limit_price_length_exceeded",
        ),
        (
            "005930",
            "10000000000",
            "70000",
            "kb_order_quantity_length_exceeded",
        ),
        ("005930\n", "1", "70000", "kb_invalid_symbol"),
    ];
    for (sym, q, p, expected_reason) in cases {
        let bad = KbNewOrderRequest::limit(sym, OrderSide::Buy, qty(q)?, price(p, "KRW")?);
        assert_eq!(
            rt.block_on(client.submit_order(&guard, &bad, &ledger, &clk, dl)),
            Err(KbOrderError::PreSendRejected {
                reason: expected_reason.to_owned()
            })
        );
    }
    assert_eq!(ledger.claim_calls(), 0);
    assert!(srv.finish()?.is_empty());
    Ok(())
}
