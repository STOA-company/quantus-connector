use quantus_connector::{
    BinanceConfig, BinanceEnv, BinanceErrorKind, BinanceNewOrderRequest, BinanceOrderClient,
    BinanceOrderDispatchOutcome, BinanceOrderError, BinanceOrderSubmitOutcome, BinanceWriteGuard,
    LedgerState, Mode, OrderSide, Product,
};
use rust_decimal::Decimal;

use crate::{
    ledger::{
        build_client, creds, deadline, fixed_clock, intent, order_approval, policy, runtime, scope,
        TestLedger, TestResult,
    },
    server::{json_ok, json_status, MockBinanceOrderServer, MockReply},
};

#[test]
fn binance_order_client_blocks_prod_live_hosts_dry_run_and_mode_live_with_zero_claims() -> TestResult
{
    let clk = fixed_clock()?;
    let srv = MockBinanceOrderServer::start(Vec::new())?;

    // Layer 4: BinanceEnv::Prod and live hosts blocked at BinanceOrderClient::new
    assert!(matches!(
        BinanceOrderClient::new(
            BinanceConfig::new(creds())
                .with_env(BinanceEnv::Prod)
                .with_dry_run(false)
                .with_spot_base_url(srv.origin.clone())
        ),
        Err(BinanceOrderError::PreSendRejected { .. })
    ));
    for host in [
        "https://api.binance.com",
        "https://fapi.binance.com",
        "https://testnet.binance.vision",
    ] {
        assert!(matches!(
            BinanceOrderClient::new(
                BinanceConfig::new(creds())
                    .with_dry_run(false)
                    .with_spot_base_url(host)
            ),
            Err(BinanceOrderError::PreSendRejected { .. })
        ));
    }

    // Default config has dry_run == true -> claim 0, HTTP 0
    let dry_client = build_client(Some(&srv.origin), None, true)?;
    assert!(dry_client.is_dry_run());
    let ledger = TestLedger::new();
    let rt = runtime()?;
    let sc = scope(Product::Spot, Mode::Paper);
    let pol = policy(&sc, "100000", 1)?;
    let key = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, 1);
    let req =
        BinanceNewOrderRequest::spot_market_quote_buy("BTC/USDT", Decimal::from_str_exact("50")?);
    let app = order_approval(&sc, &key, &req, 1)?;
    let guard = BinanceWriteGuard {
        policy: &pol,
        approval: &app,
        intent_key: &key,
        scope: &sc,
    };
    assert!(matches!(
        rt.block_on(dry_client.submit_order(&guard, &req, &ledger, &clk, deadline()?)),
        Err(BinanceOrderError::PolicyRejected { ref reason }) if reason == "binance_dry_run_active"
    ));

    // Layer 5: Mode::Live blocked even with dry_run == false -> claim 0, HTTP 0
    let active_client = build_client(Some(&srv.origin), None, false)?;
    let live_sc = scope(Product::Spot, Mode::Live);
    let live_pol = policy(&live_sc, "100000", 1)?;
    let live_app = order_approval(&live_sc, &key, &req, 1)?;
    let live_guard = BinanceWriteGuard {
        policy: &live_pol,
        approval: &live_app,
        intent_key: &key,
        scope: &live_sc,
    };
    assert!(matches!(
        rt.block_on(active_client.submit_order(&live_guard, &req, &ledger, &clk, deadline()?)),
        Err(BinanceOrderError::PolicyRejected { ref reason }) if reason == "binance_live_mode_forbidden"
    ));

    assert_eq!(ledger.claim_calls(), 0);
    assert!(srv.finish()?.is_empty());
    Ok(())
}

#[test]
fn binance_wire_faults_408_429_5xx_dup_tcp_drop_map_to_unknown() -> TestResult {
    let clk = fixed_clock()?;
    let srv = MockBinanceOrderServer::start(vec![
        MockReply::DropTcp,
        json_status(408, r#"{"code":-1007,"msg":"Timeout"}"#),
        json_status(429, r#"{"code":-1003,"msg":"Too many requests"}"#),
        json_status(503, r#"{"code":-1000,"msg":"Service unavailable"}"#),
        json_status(400, r#"{"code":-2010,"msg":"Duplicate order sent."}"#),
        json_status(
            400,
            r#"{"code":-1106,"msg":"Parameter sent when not required"}"#,
        ),
    ])?;
    let client = build_client(Some(&srv.origin), None, false)?;
    let ledger = TestLedger::new();
    let rt = runtime()?;
    let sc = scope(Product::Spot, Mode::Paper);
    let pol = policy(&sc, "100000", 1)?;

    for leg in 1_u32..=6 {
        let key = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, leg);
        let req = BinanceNewOrderRequest::spot_market_quote_buy(
            "BTC/USDT",
            Decimal::from_str_exact("50")?,
        );
        let app = order_approval(&sc, &key, &req, 1)?;
        let guard = BinanceWriteGuard {
            policy: &pol,
            approval: &app,
            intent_key: &key,
            scope: &sc,
        };
        let out = rt.block_on(client.submit_order(&guard, &req, &ledger, &clk, deadline()?))?;
        assert!(matches!(
            out,
            BinanceOrderSubmitOutcome::Dispatched {
                outcome: BinanceOrderDispatchOutcome::Unknown { .. },
                ..
            }
        ));
    }
    assert_eq!(srv.finish()?.len(), 6);
    Ok(())
}

#[test]
fn binance_definite_4xx_rejections_return_sanitized_code_without_raw_msg() -> TestResult {
    let clk = fixed_clock()?;
    let srv = MockBinanceOrderServer::start(vec![
        json_status(
            400,
            r#"{"code":-1013,"msg":"Filter failure acct-secret-leak-999"}"#,
        ),
        json_status(
            400,
            r#"{"code":-2019,"msg":"Margin insufficient for secret-account-123"}"#,
        ),
    ])?;
    let client = build_client(Some(&srv.origin), None, false)?;
    let ledger = TestLedger::new();
    let rt = runtime()?;
    let sc = scope(Product::Spot, Mode::Paper);
    let pol = policy(&sc, "100000", 1)?;

    for (leg, expected_code, expected_kind) in [
        (7_u32, -1013_i64, BinanceErrorKind::FilterFailure),
        (8_u32, -2019_i64, BinanceErrorKind::InsufficientBalance),
    ] {
        let key = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, leg);
        let req = BinanceNewOrderRequest::spot_market_quote_buy(
            "BTC/USDT",
            Decimal::from_str_exact("50")?,
        );
        let app = order_approval(&sc, &key, &req, 1)?;
        let guard = BinanceWriteGuard {
            policy: &pol,
            approval: &app,
            intent_key: &key,
            scope: &sc,
        };
        let out = rt.block_on(client.submit_order(&guard, &req, &ledger, &clk, deadline()?))?;
        let BinanceOrderSubmitOutcome::Dispatched {
            outcome:
                BinanceOrderDispatchOutcome::Rejected {
                    code,
                    error_kind,
                    reason,
                },
            ..
        } = out
        else {
            return Err("expected definite 4xx Rejected outcome".into());
        };
        assert_eq!(code, expected_code);
        assert_eq!(error_kind, expected_kind);
        assert!(!reason.contains("secret") && !reason.contains("leak"));
    }
    assert_eq!(srv.finish()?.len(), 2);
    Ok(())
}

#[test]
fn binance_claim_failure_sends_zero_http_and_record_outcome_failure_returns_unknown() -> TestResult
{
    let clk = fixed_clock()?;
    let srv = MockBinanceOrderServer::start(vec![json_ok(
        r#"{"symbol":"BTCUSDT","orderId":7777,"clientOrderId":"cid-fault-2","status":"NEW"}"#,
    )])?;
    let client = build_client(Some(&srv.origin), None, false)?;
    let ledger = TestLedger::new();
    let rt = runtime()?;
    let sc = scope(Product::Spot, Mode::Paper);
    let pol = policy(&sc, "100000", 1)?;

    // Fault point 1: claim_sending fails -> Err(LedgerUnavailable), 0 HTTP
    ledger.inject_next_claim_failure("db_write_timeout");
    let k1 = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, 1);
    let r1 =
        BinanceNewOrderRequest::spot_market_quote_buy("BTC/USDT", Decimal::from_str_exact("25")?);
    let a1 = order_approval(&sc, &k1, &r1, 1)?;
    let g1 = BinanceWriteGuard {
        policy: &pol,
        approval: &a1,
        intent_key: &k1,
        scope: &sc,
    };
    assert!(matches!(
        rt.block_on(client.submit_order(&g1, &r1, &ledger, &clk, deadline()?)),
        Err(BinanceOrderError::LedgerUnavailable { .. })
    ));

    // Fault point 2: exchange accepts HTTP 200, THEN record_outcome fails -> Unknown (HTTP == 1)
    ledger.inject_next_record_outcome_failure("disk_full");
    let k2 = intent(&sc.account_ref, "BTC/USDT", OrderSide::Buy, 2);
    let r2 =
        BinanceNewOrderRequest::spot_market_quote_buy("BTC/USDT", Decimal::from_str_exact("25")?)
            .with_client_order_id("cid-fault-2");
    let a2 = order_approval(&sc, &k2, &r2, 1)?;
    let g2 = BinanceWriteGuard {
        policy: &pol,
        approval: &a2,
        intent_key: &k2,
        scope: &sc,
    };
    let out2 = rt.block_on(client.submit_order(&g2, &r2, &ledger, &clk, deadline()?))?;
    assert!(matches!(
        out2,
        BinanceOrderSubmitOutcome::Dispatched {
            outcome: BinanceOrderDispatchOutcome::Unknown { ref reason },
            record: None,
            ..
        } if reason.contains("binance_ledger_record_outcome_failed")
    ));
    let stuck = ledger.snapshot(&k2).ok_or("missing sending record")?;
    assert!(matches!(stuck.state, LedgerState::Sending));

    assert_eq!(srv.finish()?.len(), 1);
    Ok(())
}
