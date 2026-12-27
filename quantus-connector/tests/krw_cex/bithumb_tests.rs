//! Offline loopback wire-mock tests for Bithumb (v1/v2 mixed REST, naive KST candle `to`,
//! JWT required `timestamp` ms integer, `client_order_id`, sparse v2 create/cancel, reconcile).
use qb_types::{time::FixedClock, Observed};
use quantus_connector::{
    krw_cancel_fingerprint, krw_order_fingerprint, parse_strict_krw_json, parse_wire_decimal,
    sha512_hex, AmountStepScope, BithumbConfig, BithumbOrderClient, BithumbReadClient,
    KrwCancelOrderRequest, KrwCancelOutcome, KrwCancelSubmitOutcome, KrwCandleWindow, KrwErrorKind,
    KrwJson, KrwNewOrderRequest, KrwObserved, KrwOrderDispatchOutcome, KrwOrderError,
    KrwOrderLookup, KrwOrderSubmitOutcome, KrwReconcileTarget, KrwTimeframe, KrwVenue,
    KrwWriteGuard, LedgerState, OrderSide, ReconcileStatus, KRW_COIN_LIMIT_ONLY_REASON,
};
use rust_decimal::Decimal;

use crate::{
    ledger::{allow_policy, approval_for, demo_scope, make_intent, MemLedger},
    server::{
        deadline_5s, instant_at, json_429, json_ok, json_status, run_async, test_creds,
        verify_bearer_jwt, MockKrwServer, BASE_UNIX_SECS, TEST_SECRET,
    },
};

fn dec(s: &str) -> Result<Decimal, Box<dyn std::error::Error>> {
    parse_wire_decimal(s).ok_or_else(|| format!("bad decimal {s}").into())
}

#[test]
fn bithumb_public_rules_scientific_ticker_and_naive_kst_to(
) -> Result<(), Box<dyn std::error::Error>> {
    run_async(async {
        let srv = MockKrwServer::start(vec![
            json_ok(r#"[{"market":"KRW-BTC","market_warning":"NONE"}]"#),
            json_ok(
                r#"[{"market":"KRW-BTC","trade_price":108553000,"trade_volume":9e-05,"acc_trade_volume_24h":360.34694815,"timestamp":1788096372643}]"#,
            ),
            json_ok(
                r#"[{"candle_date_time_utc":"2026-08-23T15:00:00","opening_price":100,"high_price":110,"low_price":90,"trade_price":105,"candle_acc_trade_volume":1.2}]"#,
            ),
        ])?;
        let clock = FixedClock(instant_at(BASE_UNIX_SECS)?);
        let scope = demo_scope(KrwVenue::Bithumb);
        let client = BithumbReadClient::new(BithumbConfig::new(&srv.origin, test_creds()))?;

        let KrwObserved::Known(markets) = client
            .fetch_markets(&scope, None, &clock, deadline_5s()?)
            .await?
        else {
            return Err("expected markets".into());
        };
        let btc = markets.first().ok_or("missing btc")?;
        assert_eq!(btc.amount_step, Some(dec("0.00000001")?));
        assert_eq!(
            btc.public_rules.as_ref().and_then(|r| r.amount_step_scope),
            Some(AmountStepScope::OrderQuantity)
        );

        let KrwObserved::Known(ticker) = client
            .fetch_ticker(&scope, "BTC/KRW", &clock, deadline_5s()?)
            .await?
        else {
            return Err("expected ticker".into());
        };
        assert_eq!(ticker.price.amount(), "108553000");

        let win = KrwCandleWindow {
            since_ms: None,
            until_ms: Some(1_787_583_599_999),
            limit: 1,
        };
        assert!(matches!(
            client.fetch_candles(&scope, "BTC/KRW", KrwTimeframe::D1, win, &clock, deadline_5s()?).await?,
            KrwObserved::Known(c) if c.len() == 1
        ));
        let reqs = srv.finish()?;
        let creq = reqs.get(2).ok_or("missing candle req")?;
        assert!(creq.raw_query.contains("to=2026-08-25T00%3A00%3A00"));
        assert!(!creq.raw_query.contains('Z'));
        Ok(())
    })
}

#[test]
fn bithumb_jwt_timestamp_v1_v2_private_reads_and_errors() -> Result<(), Box<dyn std::error::Error>>
{
    run_async(async {
        let srv = MockKrwServer::start(vec![
            json_ok(r#"[{"currency":"KRW","balance":"50000","locked":"0"}]"#),
            json_ok(
                r#"{"data":[{"order_id":"bt-1","client_order_id":"cid-1","market":"KRW-BTC","side":"bid","order_type":"limit","price":"50000000","volume":"0.01","executed_volume":"0","remaining_volume":"0.01","state":"wait"}]}"#,
            ),
            json_ok(
                r#"{"data":[{"order_id":"bt-done-1","market":"KRW-BTC","side":"bid","order_type":"limit"}]}"#,
            ),
            json_ok(
                r#"{"uuid":"bt-done-1","market":"KRW-BTC","side":"bid","ord_type":"limit","state":"done","volume":"0.01","executed_volume":"0.01","trades":[{"uuid":"fill-1","price":"50000000","volume":"0.01","funds":"500000","created_at":"2026-08-30T10:00:00+09:00"}]}"#,
            ),
            json_status(
                401,
                r#"{"error":{"name":"NotAllowIP","message":"ip blocked"}}"#,
            ),
            json_ok(r#"{"error":{"name":404,"message":"Code not found"}}"#),
            json_429(
                r#"{"error":{"name":"rate_limit","message":"too fast"}}"#,
                "1",
            ),
        ])?;
        let clock = FixedClock(instant_at(BASE_UNIX_SECS)?);
        let scope = demo_scope(KrwVenue::Bithumb);
        let client = BithumbReadClient::new(BithumbConfig::new(&srv.origin, test_creds()))?;

        assert!(matches!(
            client
                .fetch_balances(&scope, &clock, deadline_5s()?)
                .await?,
            KrwObserved::Known(_)
        ));
        assert!(
            matches!(client.fetch_open_orders(&scope, Some("BTC/KRW"), &clock, deadline_5s()?).await?, KrwObserved::Known(v) if v.len() == 1)
        );
        assert!(
            matches!(client.fetch_my_trades(&scope, Some("BTC/KRW"), None, Some(999), &clock, deadline_5s()?).await?, KrwObserved::Known(v) if v.len() == 1)
        );
        assert!(
            matches!(client.fetch_balances(&scope, &clock, deadline_5s()?).await?, KrwObserved::Unknown { error } if error.kind == KrwErrorKind::Authentication && error.code.as_deref() == Some("NotAllowIP"))
        );
        assert!(
            matches!(client.fetch_ticker(&scope, "NOPE/KRW", &clock, deadline_5s()?).await?, KrwObserved::Unknown { error } if error.kind == KrwErrorKind::SymbolNotFound)
        );
        assert!(
            matches!(client.fetch_ticker(&scope, "BTC/KRW", &clock, deadline_5s()?).await?, KrwObserved::Unknown { error } if error.kind == KrwErrorKind::RateLimited && error.raw_body.as_deref().is_some_and(|b| b.contains("too fast")))
        );

        let reqs = srv.finish()?;
        let bal_jwt =
            verify_bearer_jwt(reqs.first().ok_or("missing req 0")?, TEST_SECRET, "HS256")?;
        assert_eq!(
            bal_jwt.get("timestamp").and_then(KrwJson::as_i64),
            Some(BASE_UNIX_SECS * 1000)
        );
        assert_eq!(
            reqs.get(1).map(|r| r.path.as_str()),
            Some("/v2/orders/pending")
        );
        assert!(reqs
            .get(2)
            .is_some_and(|r| r.path == "/v2/orders/history" && r.raw_query.contains("limit=50")));
        assert_eq!(reqs.get(3).map(|r| r.path.as_str()), Some("/v1/order"));
        Ok(())
    })
}

#[test]
fn bithumb_preflight_rejects_dot_cid_and_krw_market_order() -> Result<(), Box<dyn std::error::Error>>
{
    run_async(async {
        let srv = MockKrwServer::start(vec![])?;
        let now = instant_at(BASE_UNIX_SECS)?;
        let clock = FixedClock(now);
        let scope = demo_scope(KrwVenue::Bithumb);
        let policy = allow_policy(KrwVenue::Bithumb, "5000000")?;
        let ledger = MemLedger::new();
        let read = BithumbReadClient::new(BithumbConfig::new(&srv.origin, test_creds()))?;
        let write = BithumbOrderClient::new(BithumbConfig::new(&srv.origin, test_creds()))?;

        let bad_lkp = KrwOrderLookup::by_client_order_id("BTC/KRW", "bad.dot");
        assert!(matches!(
            read.fetch_order(&scope, &bad_lkp, &clock, deadline_5s()?).await?,
            KrwObserved::Unknown { error } if error.kind == KrwErrorKind::InvalidOrder
        ));
        let im = make_intent("bt-mkt", "BTC/KRW", OrderSide::Buy, 1);
        let rm = KrwNewOrderRequest::market("BTC/KRW", OrderSide::Buy, dec("10000")?);
        let apm = approval_for(&im, krw_order_fingerprint(&scope, &im, &rm)?, now);
        let gm = KrwWriteGuard {
            scope: &scope,
            intent_key: &im,
            policy: &policy,
            approval: &apm,
        };
        let res_m = write
            .submit_order(&gm, &rm, &ledger, &clock, deadline_5s()?)
            .await;
        assert_eq!(
            res_m,
            Err(KrwOrderError::PreSendRejected {
                reason: KRW_COIN_LIMIT_ONLY_REASON.to_owned()
            })
        );
        let rdot =
            KrwNewOrderRequest::limit("BTC/KRW", OrderSide::Buy, dec("0.001")?, dec("50000000")?)
                .with_client_order_id("bad.dot");
        let res_d = write
            .submit_order(&gm, &rdot, &ledger, &clock, deadline_5s()?)
            .await;
        assert_eq!(
            res_d,
            Err(KrwOrderError::PreSendRejected {
                reason: "invalid_bithumb_client_order_id".to_owned()
            })
        );
        assert_eq!(write.live_write_calls(), 0);
        assert_eq!(srv.finish()?.len(), 0);
        Ok(())
    })
}

#[test]
fn bithumb_v2_order_cancel_and_reconcile() -> Result<(), Box<dyn std::error::Error>> {
    run_async(async {
        let srv = MockKrwServer::start(vec![
            json_status(
                201,
                r#"{"order_id":"bt-ord-1","market":"KRW-BTC","side":"bid","order_type":"limit","created_at":"2026-08-30T09:00:00+09:00"}"#,
            ),
            json_ok(r#"{"order_id":"bt-ord-1","created_at":"2026-08-30T09:00:01+09:00"}"#),
            json_ok(
                r#"{"uuid":"bt-ord-1","client_order_id":"bt_cid-1","market":"KRW-BTC","side":"bid","ord_type":"limit","price":"50000000","volume":"0.001","executed_volume":"0.001","remaining_volume":"0","state":"done","created_at":"2026-08-30T09:00:00+09:00","trades":[{"uuid":"ft-1","price":"50000000","volume":"0.001","funds":"50000"}]}"#,
            ),
        ])?;
        let now = instant_at(BASE_UNIX_SECS)?;
        let clock = FixedClock(now);
        let scope = demo_scope(KrwVenue::Bithumb);
        let policy = allow_policy(KrwVenue::Bithumb, "5000000")?;
        let ledger = MemLedger::new();
        let read = BithumbReadClient::new(BithumbConfig::new(&srv.origin, test_creds()))?;
        let write = BithumbOrderClient::new(BithumbConfig::new(&srv.origin, test_creds()))?;

        let i1 = make_intent("bt-r1", "BTC/KRW", OrderSide::Buy, 1);
        let r1 =
            KrwNewOrderRequest::limit("BTC/KRW", OrderSide::Buy, dec("0.001")?, dec("50000000")?)
                .with_client_order_id("bt_cid-1");
        let ap1 = approval_for(&i1, krw_order_fingerprint(&scope, &i1, &r1)?, now);
        let g1 = KrwWriteGuard {
            scope: &scope,
            intent_key: &i1,
            policy: &policy,
            approval: &ap1,
        };
        let o1 = write
            .submit_order(&g1, &r1, &ledger, &clock, deadline_5s()?)
            .await?;
        assert!(matches!(
            o1,
            KrwOrderSubmitOutcome::Dispatched {
                outcome: KrwOrderDispatchOutcome::Accepted { .. },
                ..
            }
        ));

        let ic = make_intent("bt-c1", "BTC/KRW", OrderSide::Buy, 2);
        let rc = KrwCancelOrderRequest::new(i1.clone(), "BTC/KRW", "bt-ord-1");
        let apc = approval_for(&ic, krw_cancel_fingerprint(&scope, &ic, &rc)?, now);
        let gc = KrwWriteGuard {
            scope: &scope,
            intent_key: &ic,
            policy: &policy,
            approval: &apc,
        };
        let oc = write
            .cancel_order(&gc, &rc, &ledger, &clock, deadline_5s()?)
            .await?;
        assert!(matches!(
            oc,
            KrwCancelSubmitOutcome::Dispatched {
                outcome: KrwCancelOutcome::CancelPendingReconcile { .. },
                ..
            }
        ));
        assert!(matches!(
            ledger.get(&ic).map(|r| r.state),
            Some(LedgerState::Unknown { .. })
        ));

        let tgt = KrwReconcileTarget {
            intent_key: i1,
            symbol: "BTC/KRW".to_owned(),
            client_order_id: "bt_cid-1".to_owned(),
            order_id: Some("bt-ord-1".to_owned()),
        };
        let Observed::Known(snap) = read
            .reconcile_order(&scope, &tgt, &ledger, &clock, deadline_5s()?)
            .await?
        else {
            return Err("expected reconciled".into());
        };
        assert_eq!(snap.status, ReconcileStatus::Closed);
        assert_eq!(write.live_write_calls(), 0);
        verify_bithumb_v2_post(&srv.finish()?)
    })
}

fn verify_bithumb_v2_post(
    reqs: &[crate::server::CapturedReq],
) -> Result<(), Box<dyn std::error::Error>> {
    let post = reqs.first().ok_or("missing post")?;
    assert_eq!(post.method, "POST");
    assert_eq!(post.path, "/v2/orders");
    let body = parse_strict_krw_json(post.body.as_bytes())?;
    assert_eq!(
        body.get("order_type").and_then(KrwJson::as_str),
        Some("limit")
    );
    assert!(body.get("ord_type").is_none());
    let qs = "market=KRW-BTC&side=bid&order_type=limit&volume=0.001&price=50000000&client_order_id=bt_cid-1";
    let jwt = verify_bearer_jwt(post, TEST_SECRET, "HS256")?;
    assert_eq!(
        jwt.get("query_hash").and_then(KrwJson::as_str),
        Some(sha512_hex(qs).as_str())
    );
    let del = reqs.get(1).ok_or("missing delete")?;
    assert_eq!(del.method, "DELETE");
    assert_eq!(del.path, "/v2/order");
    assert_eq!(del.raw_query, "order_id=bt-ord-1");
    Ok(())
}
