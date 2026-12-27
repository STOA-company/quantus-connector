//! Fail-closed prod guards, secret redaction, HTTP 429 body preservation, error mapping, reconcile.
use qb_types::{time::Clock, Observed};
use quantus_connector::{
    bitget_order_fingerprint, BitgetErrorKind, BitgetNewOrderRequest, BitgetOrderClient,
    BitgetOrderDispatchOutcome, BitgetOrderError, BitgetOrderSubmitOutcome, BitgetReconcileTarget,
    BitgetWriteGuard, Broker, BrokerConfig, ConnectorError, LedgerState, Mode, OrderSide, Product,
    ReconcileStatus,
};
use rust_decimal::Decimal;

use crate::{
    ledger::TestBitgetLedger,
    server::{
        err_code, json_ok, reply_429, run_async, test_approval, test_clock, test_config,
        test_creds, test_deadline, test_intent, test_policy, test_scope, MockBitgetServer,
        MockReply, TestResult, TEST_KEY, TEST_PASSPHRASE, TEST_SECRET,
    },
};

#[test]
fn prod_write_guard_host_allowlist_and_secret_redaction() -> TestResult {
    let creds = test_creds();
    let cfg = test_config("http://127.0.0.1:18080");
    let (dbg_creds, dbg_cfg) = (format!("{creds:?}"), format!("{cfg:?}"));
    for secret in [TEST_KEY, TEST_SECRET, TEST_PASSPHRASE] {
        assert!(!dbg_creds.contains(secret));
        assert!(!dbg_cfg.contains(secret));
    }
    for forbidden in [
        "https://api.bitget.com",
        "https://evil.example",
        "http://127.0.0.1.evil.com",
        "http://user@127.0.0.1:8080",
        "http://127.0.0.1:0",
        "http://127.0.0.1:080",
        "http://localhost.:8080",
    ] {
        let c = test_config(forbidden).with_approved_external_read_hosts(true);
        assert!(matches!(
            BitgetOrderClient::new(c),
            Err(BitgetOrderError::InvalidConfig { .. })
        ));
    }
    assert!(matches!(
        Broker::read_only(BrokerConfig::new().with_bitget(test_config("https://api.bitget.com"))),
        Err(ConnectorError::InvalidConfig { .. })
    ));
    assert!(Broker::read_only(BrokerConfig::new().with_bitget(
        test_config("https://api.bitget.com").with_approved_external_read_hosts(true)
    ))
    .is_ok());
    for bad_ext in [
        "http://api.bitget.com",
        "https://api.bitget.com:8443",
        "https://api.bitget.com.evil.com",
    ] {
        assert!(Broker::read_only(
            BrokerConfig::new()
                .with_bitget(test_config(bad_ext).with_approved_external_read_hosts(true))
        )
        .is_err());
    }
    Ok(())
}

#[test]
fn live_mode_is_rejected_with_zero_http_on_reads_and_writes() -> TestResult {
    run_async(async {
        let srv = MockBitgetServer::start(vec![])?;
        let broker = Broker::read_only(BrokerConfig::new().with_bitget(test_config(&srv.origin)))?;
        let client = BitgetOrderClient::new(test_config(&srv.origin))?;
        let live_scope = test_scope(Product::Spot, Mode::Live);
        let (clock, dl) = (test_clock()?, test_deadline()?);
        assert!(matches!(
            broker.balances(&live_scope, &clock, dl).await,
            Err(ConnectorError::Unsupported { ref reason }) if reason == "bitget_live_mode_forbidden"
        ));
        let req = BitgetNewOrderRequest::limit(
            "BTC/USDT",
            OrderSide::Buy,
            Decimal::ONE,
            Decimal::from(100),
        );
        let k = test_intent("BTC/USDT", OrderSide::Buy, 1);
        let pol = test_policy(&live_scope, "1000")?;
        let appr = test_approval(&k, bitget_order_fingerprint(&live_scope, &req)?)?;
        let g = BitgetWriteGuard {
            policy: &pol,
            approval: &appr,
            intent_key: &k,
            scope: &live_scope,
        };
        let ledger = TestBitgetLedger::default();
        assert!(matches!(
            client.submit_order(&g, &req, &ledger, &clock, dl).await,
            Err(BitgetOrderError::PolicyRejected { ref reason }) if reason == "bitget_live_mode_forbidden"
        ));
        assert_eq!(srv.requests()?.len(), 0);
        assert_eq!(client.live_write_calls(), 0);
        Ok(())
    })
}

#[test]
fn http_429_preserves_json_and_plain_body_and_retry_after() -> TestResult {
    run_async(async {
        let srv = MockBitgetServer::start(vec![
            reply_429(
                vec![("Retry-After", "120")],
                r#"{"code":"1001","msg":"IP banned until 1700000000000"}"#,
            ),
            reply_429(vec![("Retry-After", "1.5")], "slow down\r\nnow"),
        ])?;
        let client = BitgetOrderClient::new(test_config(&srv.origin))?;
        let clock = test_clock()?;
        let dl = test_deadline()?;
        let scope = test_scope(Product::Spot, Mode::Demo);
        let policy = test_policy(&scope, "10000")?;
        let ledger = TestBitgetLedger::default();

        let req = BitgetNewOrderRequest::limit(
            "BTC/USDT",
            OrderSide::Buy,
            Decimal::new(1, 2),
            Decimal::from(50_000),
        );
        let k1 = test_intent("BTC/USDT", OrderSide::Buy, 1);
        let a1 = test_approval(&k1, bitget_order_fingerprint(&scope, &req)?)?;
        let g1 = BitgetWriteGuard {
            policy: &policy,
            approval: &a1,
            intent_key: &k1,
            scope: &scope,
        };
        let o1 = client.submit_order(&g1, &req, &ledger, &clock, dl).await?;
        let BitgetOrderSubmitOutcome::Dispatched {
            outcome: BitgetOrderDispatchOutcome::Unknown { reason, rate_limit },
            ..
        } = o1
        else {
            return Err("expected Unknown on 429".into());
        };
        let rl = rate_limit.ok_or("missing rate_limit info")?;
        assert_eq!(rl.http_status, 429);
        assert_eq!(rl.code.as_deref(), Some("1001"));
        assert!(rl.message.contains("IP banned until 1700000000000"));
        assert_eq!(rl.retry_after_ms, Some(120_000));
        assert!(reason.contains("bitget_http_429_code_1001_rate_limited"));
        assert!(matches!(
            ledger.record(&k1).map(|r| r.state),
            Some(LedgerState::Unknown { .. })
        ));

        let broker = Broker::read_only(BrokerConfig::new().with_bitget(test_config(&srv.origin)))?;
        let b429 = broker.balances(&scope, &clock, dl).await?;
        assert!(matches!(
            b429,
            Observed::Unknown { ref reason }
                if reason.contains("slow downnow") && reason.contains("retry_after_ms=1500")
        ));
        Ok(())
    })
}

#[test]
fn ambiguous_errors_stay_unknown_while_40711_rejects() -> TestResult {
    run_async(async {
        let srv = MockBitgetServer::start(vec![
            err_code(200, "40010", "Request timeout"),
            err_code(400, "40725", "Ambiguous order state"),
            err_code(400, "45001", "Query clientOid"),
            err_code(400, "25212", "Duplicate clientOid"),
            err_code(400, "99999", "Unmapped exchange error"),
            err_code(503, "00000", "Service unavailable"),
            MockReply::DropTcp,
            err_code(400, "40711", "Insufficient balance"),
        ])?;
        let client = BitgetOrderClient::new(test_config(&srv.origin))?;
        let clock = test_clock()?;
        let dl = test_deadline()?;
        let scope = test_scope(Product::Spot, Mode::Demo);
        let policy = test_policy(&scope, "10000")?;
        let ledger = TestBitgetLedger::default();
        let req = BitgetNewOrderRequest::limit(
            "BTC/USDT",
            OrderSide::Buy,
            Decimal::new(1, 2),
            Decimal::from(50_000),
        );

        for leg in 2..=8_u32 {
            let k = test_intent("BTC/USDT", OrderSide::Buy, leg);
            let a = test_approval(&k, bitget_order_fingerprint(&scope, &req)?)?;
            let g = BitgetWriteGuard {
                policy: &policy,
                approval: &a,
                intent_key: &k,
                scope: &scope,
            };
            let out = client.submit_order(&g, &req, &ledger, &clock, dl).await?;
            assert!(matches!(
                out,
                BitgetOrderSubmitOutcome::Dispatched {
                    outcome: BitgetOrderDispatchOutcome::Unknown { .. },
                    ..
                }
            ));
        }

        let k9 = test_intent("BTC/USDT", OrderSide::Buy, 9);
        let a9 = test_approval(&k9, bitget_order_fingerprint(&scope, &req)?)?;
        let g9 = BitgetWriteGuard {
            policy: &policy,
            approval: &a9,
            intent_key: &k9,
            scope: &scope,
        };
        let o9 = client.submit_order(&g9, &req, &ledger, &clock, dl).await?;
        assert!(matches!(
            o9,
            BitgetOrderSubmitOutcome::Dispatched {
                outcome: BitgetOrderDispatchOutcome::Rejected {
                    ref code,
                    error_kind: BitgetErrorKind::InsufficientBalance,
                    ..
                },
                ..
            } if code == "40711"
        ));
        Ok(())
    })
}

#[test]
fn reconcile_conservation_uta_fallback_and_spot_quote_buy_fail_closed() -> TestResult {
    run_async(async {
        let srv = MockBitgetServer::start(vec![
            // Partial fill then cancelled (0.004 filled + 0.006 cancelled == 0.01 accepted)
            json_ok(
                r#"[{"symbol":"BTCUSDT","orderId":"ord-10","clientOid":"cid-10","side":"buy","orderType":"limit","size":"0.01","price":"50000","baseVolume":"0.004","status":"cancelled","cTime":"1000"}]"#,
            ),
            json_ok(
                r#"{"fillList":[{"tradeId":"t1","orderId":"ord-10","side":"buy","price":"50000","baseVolume":"0.004","feeDetail":[{"feeCoin":"USDT","totalFee":"0.1"}],"cTime":"1500"}]}"#,
            ),
            // Spot market buy QuoteCoin must fail closed to Unknown!
            json_ok(
                r#"[{"symbol":"BTCUSDT","orderId":"ord-11","clientOid":"cid-11","side":"buy","orderType":"market","size":"100","baseVolume":"0.002","quoteVolume":"100","status":"filled","cTime":"1000"}]"#,
            ),
            json_ok(
                r#"[{"tradeId":"t2","orderId":"ord-11","side":"buy","priceAvg":"50000","size":"0.002","feeDetail":{"feeCoin":"USDT","totalFee":"0.1"},"cTime":"1500"}]"#,
            ),
            // UTA v3 fallback during reconcile (40085 -> v3 order-info + v3 fills)
            err_code(400, "40085", "Unified Account mode"),
            json_ok(
                r#"{"orderId":"ord-12","clientOid":"cid-12","category":"USDT-FUTURES","symbol":"BTCUSDT","side":"sell","orderType":"limit","qty":"0.02","price":"60000","cumExecQty":"0.02","orderStatus":"filled","createdTime":"2000"}"#,
            ),
            json_ok(
                r#"{"list":[{"execId":"e-other","orderId":"ord-99","symbol":"ETHUSDT","side":"sell","execPrice":"3000","execQty":"1","feeDetail":[],"createdTime":"2000"},{"execId":"e-12","orderId":"ord-12","symbol":"BTCUSDT","side":"sell","execPrice":"60000","execQty":"0.02","feeDetail":[{"feeCoin":"USDT","fee":"0.2"}],"createdTime":"2500"}]}"#,
            ),
        ])?;
        let broker = Broker::read_only(BrokerConfig::new().with_bitget(test_config(&srv.origin)))?;
        let ledger = TestBitgetLedger::default();
        let clock = test_clock()?;
        let dl = test_deadline()?;
        let now = clock.now()?;

        // 1. Linear partial-fill-cancelled exact conservation
        let k10 = test_intent("BTC/USDT:USDT", OrderSide::Buy, 10);
        ledger.insert_accepted(k10.clone(), "cid-10", "ord-10", "0.01", "USDT", now)?;
        let linear = test_scope(Product::Linear, Mode::Demo);
        let t10 = BitgetReconcileTarget::new(k10.clone(), "BTC/USDT:USDT").with_order_id("ord-10");
        let Observed::Known(snap10) = broker
            .bitget_reconcile_order(&linear, &t10, &ledger, &clock, dl)
            .await?
        else {
            return Err("expected known reconcile snap10".into());
        };
        assert_eq!(snap10.status, ReconcileStatus::Closed);
        assert_eq!(snap10.cumulative_filled.value(), "0.004");
        assert_eq!(snap10.confirmed_cancelled.value(), "0.006");
        assert_eq!(snap10.open_remaining.value(), "0");

        // 2. Spot market buy QuoteCoin fails closed
        let k11 = test_intent("BTC/USDT", OrderSide::Buy, 11);
        ledger.insert_accepted(k11.clone(), "cid-11", "ord-11", "100", "USDT", now)?;
        let spot = test_scope(Product::Spot, Mode::Demo);
        let t11 = BitgetReconcileTarget::new(k11, "BTC/USDT");
        let snap11 = broker
            .bitget_reconcile_order(&spot, &t11, &ledger, &clock, dl)
            .await?;
        assert!(matches!(
            snap11,
            Observed::Unknown { ref reason } if reason == "bitget_reconcile_quote_coin_unit_ambiguous"
        ));

        // 3. UTA v3 fallback reconcile
        let k12 = test_intent("BTC/USDT:USDT", OrderSide::Sell, 12);
        ledger.insert_accepted(k12.clone(), "cid-12", "ord-12", "0.02", "USDT", now)?;
        let t12 = BitgetReconcileTarget::new(k12, "BTC/USDT:USDT");
        let Observed::Known(snap12) = broker
            .bitget_reconcile_order(&linear, &t12, &ledger, &clock, dl)
            .await?
        else {
            return Err("expected known UTA reconcile snap12".into());
        };
        assert!(broker.bitget_is_uta_active()?);
        assert_eq!(snap12.status, ReconcileStatus::Closed);
        assert_eq!(snap12.cumulative_filled.value(), "0.02");
        assert_eq!(snap12.fills.len(), 1);
        Ok(())
    })
}
