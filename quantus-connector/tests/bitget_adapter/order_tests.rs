//! Guarded write/cancel, UTA v3 fallback, perp isolated/`reduce_only`, and TP/SL parity tests.
use quantus_connector::{
    bitget_leverage_fingerprint, bitget_margin_mode_fingerprint, bitget_order_fingerprint,
    BitgetAccountSettingOutcome, BitgetHoldSide, BitgetMarginMode, BitgetNewOrderRequest,
    BitgetOrderClient, BitgetOrderDispatchOutcome, BitgetOrderError, BitgetOrderSubmitOutcome,
    BitgetOrderUnit, BitgetSetLeverageRequest, BitgetSetMarginModeRequest, BitgetWriteGuard, Mode,
    OrderSide, Product,
};
use rust_decimal::Decimal;

use crate::{
    ledger::TestBitgetLedger,
    server::{
        json_ok, run_async, test_approval, test_clock, test_config, test_deadline, test_intent,
        test_policy, test_scope, MockBitgetServer, TestResult,
    },
};

#[test]
fn spot_limit_post_golden_sig_and_base_sell_no_ref_px_leak() -> TestResult {
    run_async(async {
        let srv = MockBitgetServer::start(vec![
            json_ok(r#"{"orderId":"ord-1","clientOid":"cid-1"}"#),
            json_ok(r#"{"orderId":"ord-3","clientOid":"cid-3"}"#),
        ])?;
        let client = BitgetOrderClient::new(test_config(&srv.origin))?;
        let ledger = TestBitgetLedger::default();
        let clock = test_clock()?;
        let dl = test_deadline()?;
        let scope = test_scope(Product::Spot, Mode::Demo);
        let policy = test_policy(&scope, "1000")?;

        let req1 = BitgetNewOrderRequest::limit(
            "BTC/USDT",
            OrderSide::Buy,
            Decimal::new(1, 2),
            Decimal::from(50_000),
        )
        .with_client_oid("cid-1");
        let k1 = test_intent("BTC/USDT", OrderSide::Buy, 1);
        let a1 = test_approval(&k1, bitget_order_fingerprint(&scope, &req1)?)?;
        let g1 = BitgetWriteGuard {
            policy: &policy,
            approval: &a1,
            intent_key: &k1,
            scope: &scope,
        };
        let res1 = client.submit_order(&g1, &req1, &ledger, &clock, dl).await?;
        assert!(matches!(
            res1,
            BitgetOrderSubmitOutcome::Dispatched {
                outcome: BitgetOrderDispatchOutcome::Accepted {
                    unit: BitgetOrderUnit::BaseCoin,
                    ..
                },
                ..
            }
        ));

        let req3 = BitgetNewOrderRequest::market("BTC/USDT", OrderSide::Sell, Decimal::new(1, 2))
            .with_market_reference_price(Decimal::from(50_000))
            .with_client_oid("cid-3");
        let k3 = test_intent("BTC/USDT", OrderSide::Sell, 3);
        let a3 = test_approval(&k3, bitget_order_fingerprint(&scope, &req3)?)?;
        let g3 = BitgetWriteGuard {
            policy: &policy,
            approval: &a3,
            intent_key: &k3,
            scope: &scope,
        };
        drop(client.submit_order(&g3, &req3, &ledger, &clock, dl).await?);

        let reqs = srv.requests()?;
        let r0 = reqs.first().ok_or("missing r0")?;
        assert_eq!(r0.method, "POST");
        assert!(r0.sig_valid);
        assert_eq!(
            r0.header("access-sign"),
            Some("b00iF/fiGvRfhdN4+/3i85ne4UuJa4I/9HS4Uwu3Z5Y=")
        );
        let r1_body = reqs.get(1).ok_or("missing r1")?.body_text()?;
        assert!(!r1_body.contains("market_reference_price"));
        assert!(!r1_body.contains("marketReferencePrice"));
        assert_eq!(client.live_write_calls(), 0);
        Ok(())
    })
}

#[test]
fn spot_market_buy_uses_quote_budget_and_forbids_reduce_only() -> TestResult {
    run_async(async {
        let srv =
            MockBitgetServer::start(vec![json_ok(r#"{"orderId":"ord-2","clientOid":"cid-2"}"#)])?;
        let client = BitgetOrderClient::new(test_config(&srv.origin))?;
        let ledger = TestBitgetLedger::default();
        let clock = test_clock()?;
        let dl = test_deadline()?;
        let scope = test_scope(Product::Spot, Mode::Demo);
        let policy = test_policy(&scope, "1000")?;

        let bad_ref = BitgetNewOrderRequest::market("BTC/USDT", OrderSide::Buy, Decimal::from(100))
            .with_market_reference_price(Decimal::from(50_000));
        let k2 = test_intent("BTC/USDT", OrderSide::Buy, 2);
        let a_bad = test_approval(&k2, bitget_order_fingerprint(&scope, &bad_ref)?)?;
        let g_bad = BitgetWriteGuard {
            policy: &policy,
            approval: &a_bad,
            intent_key: &k2,
            scope: &scope,
        };
        assert!(matches!(
            client
                .submit_order(&g_bad, &bad_ref, &ledger, &clock, dl)
                .await,
            Err(BitgetOrderError::PreSendRejected { .. })
        ));

        let bad_ro = BitgetNewOrderRequest::limit(
            "BTC/USDT",
            OrderSide::Sell,
            Decimal::ONE,
            Decimal::from(100),
        )
        .with_reduce_only(true);
        let kr = test_intent("BTC/USDT", OrderSide::Sell, 9);
        let ar = test_approval(&kr, bitget_order_fingerprint(&scope, &bad_ro)?)?;
        let gr = BitgetWriteGuard {
            policy: &policy,
            approval: &ar,
            intent_key: &kr,
            scope: &scope,
        };
        assert!(matches!(
            client.submit_order(&gr, &bad_ro, &ledger, &clock, dl).await,
            Err(BitgetOrderError::PreSendRejected { .. })
        ));

        let req2 = BitgetNewOrderRequest::market("BTC/USDT", OrderSide::Buy, Decimal::from(100))
            .with_client_oid("cid-2");
        let a2 = test_approval(&k2, bitget_order_fingerprint(&scope, &req2)?)?;
        let g2 = BitgetWriteGuard {
            policy: &policy,
            approval: &a2,
            intent_key: &k2,
            scope: &scope,
        };
        let res2 = client.submit_order(&g2, &req2, &ledger, &clock, dl).await?;
        assert!(matches!(
            res2,
            BitgetOrderSubmitOutcome::Dispatched {
                outcome: BitgetOrderDispatchOutcome::Accepted {
                    unit: BitgetOrderUnit::QuoteCoin,
                    requested_base_qty: None,
                    requested_quote_amount: Some(q),
                    ..
                },
                ..
            } if q == Decimal::from(100)
        ));
        assert_eq!(srv.requests()?.len(), 1);
        Ok(())
    })
}

#[test]
fn linear_isolated_margin_and_leverage_settings_match_reference() -> TestResult {
    run_async(async {
        let srv = MockBitgetServer::start(vec![
            json_ok(r#"{"marginMode":"isolated"}"#),
            json_ok(
                r#"{"symbol":"BTCUSDT","marginCoin":"USDT","marginMode":"isolated","isolatedLongLever":"5","isolatedShortLever":"5"}"#,
            ),
            json_ok(r#"{"marginMode":"isolated","leverage":"2.5"}"#),
        ])?;
        let client = BitgetOrderClient::new(test_config(&srv.origin))?;
        let clock = test_clock()?;
        let dl = test_deadline()?;
        let scope = test_scope(Product::Linear, Mode::Demo);
        let policy = test_policy(&scope, "100000")?;

        let mm_req = BitgetSetMarginModeRequest {
            symbol: "BTC/USDT:USDT".to_owned(),
            margin_mode: BitgetMarginMode::Isolated,
        };
        let km = test_intent("BTC/USDT:USDT", OrderSide::Buy, 1);
        let am = test_approval(&km, bitget_margin_mode_fingerprint(&scope, &mm_req)?)?;
        let gm = BitgetWriteGuard {
            policy: &policy,
            approval: &am,
            intent_key: &km,
            scope: &scope,
        };
        assert!(matches!(
            client.set_margin_mode(&gm, &mm_req, &clock, dl).await?,
            BitgetAccountSettingOutcome::Applied { .. }
        ));

        let lv_req = BitgetSetLeverageRequest {
            symbol: "BTC/USDT:USDT".to_owned(),
            leverage: Decimal::new(25, 1),
            margin_mode: BitgetMarginMode::Isolated,
            hold_side: Some(BitgetHoldSide::Long),
        };
        let kl = test_intent("BTC/USDT:USDT", OrderSide::Buy, 2);
        let al = test_approval(&kl, bitget_leverage_fingerprint(&scope, &lv_req)?)?;
        let gl = BitgetWriteGuard {
            policy: &policy,
            approval: &al,
            intent_key: &kl,
            scope: &scope,
        };
        assert!(matches!(
            client.set_leverage(&gl, &lv_req, &clock, dl).await?,
            BitgetAccountSettingOutcome::Applied { .. }
        ));
        let reqs = srv.requests()?;
        assert_eq!(reqs.len(), 3);
        assert_eq!(
            reqs.first().ok_or("r0")?.body_json()?.get("marginMode"),
            Some(&serde_json::json!("isolated"))
        );
        assert!(reqs
            .get(1)
            .ok_or("r1")?
            .target
            .starts_with("/api/v2/mix/account/account?"));
        assert_eq!(
            reqs.get(2).ok_or("r2")?.body_json()?.get("leverage"),
            Some(&serde_json::json!("2.5"))
        );
        Ok(())
    })
}
