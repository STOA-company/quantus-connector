//! Offline loopback Korbit HMAC-SHA256 read, write/cancel, and reconcile tests.
use qb_types::{time::FixedClock, Observed};
use quantus_connector::{
    krw_cancel_fingerprint, krw_order_fingerprint, parse_wire_decimal, KorbitConfig,
    KorbitOrderClient, KorbitReadClient, KrwCancelOrderRequest, KrwCancelOutcome,
    KrwCancelSubmitOutcome, KrwCandleWindow, KrwErrorKind, KrwNewOrderRequest, KrwObserved,
    KrwOrderDispatchOutcome, KrwOrderError, KrwOrderLookup, KrwOrderSubmitOutcome,
    KrwReconcileTarget, KrwTickLadder, KrwTimeframe, KrwVenue, KrwWriteGuard, LedgerState,
    OrderSide, ReconcileStatus, KRW_COIN_LIMIT_ONLY_REASON,
};
use rust_decimal::Decimal;

use crate::{
    ledger::{allow_policy, approval_for, demo_scope, make_intent, MemLedger},
    server::{
        deadline_5s, instant_at, json_429, json_ok, run_async, test_creds, verify_korbit_wire_sig,
        CapturedReq, MockKrwServer, BASE_UNIX_SECS, TEST_KEY, TEST_SECRET,
    },
};

fn dec(s: &str) -> Result<Decimal, Box<dyn std::error::Error>> {
    parse_wire_decimal(s).ok_or_else(|| format!("bad decimal {s}").into())
}

#[test]
fn korbit_public_reads_omit_orderbook_limit_and_use_1d_interval(
) -> Result<(), Box<dyn std::error::Error>> {
    run_async(async {
        let srv = MockKrwServer::start(vec![
            json_ok(
                r#"{"success":true,"data":[{"symbol":"btc_krw","close":"108519000","bestBidPrice":"108519000","bestAskPrice":"108581000","high":"108882000","low":"107500000","volume":"13.5","quoteVolume":"1470187510","lastTradedAt":1788063921374}]}"#,
            ),
            json_ok(
                r#"{"success":true,"data":{"timestamp":1,"bids":[{"price":"100","qty":"2"}],"asks":[{"price":"101","qty":"3"}]}}"#,
            ),
            json_ok(
                r#"{"success":true,"data":[{"timestamp":1000,"open":"10","high":"12","low":"9","close":"11","volume":"5"}]}"#,
            ),
            json_ok(
                r#"{"success":true,"data":[{"tradeId":"1","price":"100","qty":"1","isBuyerTaker":true,"timestamp":10}]}"#,
            ),
        ])?;
        let clock = FixedClock(instant_at(BASE_UNIX_SECS)?);
        let scope = demo_scope(KrwVenue::Korbit);
        let client = KorbitReadClient::new(KorbitConfig::new(&srv.origin, test_creds()))?;

        let tick = client
            .fetch_ticker(&scope, "BTC/KRW", &clock, deadline_5s()?)
            .await?;
        assert!(matches!(tick, KrwObserved::Known(t) if t.bid.is_some()));
        let book = client
            .fetch_order_book(&scope, "BTC/KRW", &clock, deadline_5s()?)
            .await?;
        assert!(matches!(book, KrwObserved::Known(_)));
        let win = KrwCandleWindow {
            since_ms: None,
            until_ms: None,
            limit: 5,
        };
        let cdl = client
            .fetch_candles(
                &scope,
                "BTC/KRW",
                KrwTimeframe::D1,
                win,
                &clock,
                deadline_5s()?,
            )
            .await?;
        assert!(matches!(cdl, KrwObserved::Known(_)));
        let pt = client
            .fetch_public_trades(&scope, "BTC/KRW", 5, &clock, deadline_5s()?)
            .await?;
        assert!(
            matches!(pt, KrwObserved::Known(v) if v.first().map(|x| x.side) == Some(OrderSide::Buy))
        );

        let reqs = srv.finish()?;
        assert_eq!(reqs.len(), 4);
        assert_eq!(
            reqs.get(1).map(|r| r.raw_query.as_str()),
            Some("symbol=btc_krw")
        );
        assert!(reqs
            .get(2)
            .is_some_and(|r| r.raw_query.contains("interval=1D")));
        Ok(())
    })
}

#[test]
fn korbit_hmac_balance_http200_errors_and_symbol_guards() -> Result<(), Box<dyn std::error::Error>>
{
    run_async(async {
        let srv = MockKrwServer::start(vec![
            json_ok(
                r#"{"success":true,"data":[{"currency":"krw","available":"10000","tradeInUse":"2000","withdrawalInUse":"500"}]}"#,
            ),
            json_ok(r#"{"success":false,"error":{"code":400,"message":"NO_BALANCE"}}"#),
            json_ok(r#"{"success":false,"error":{"code":400,"message":"EXCEED_TIME_WINDOW"}}"#),
            json_429(
                r#"{"success":false,"error":{"code":429,"message":"RATE_LIMIT"}}"#,
                "4",
            ),
        ])?;
        let clock = FixedClock(instant_at(BASE_UNIX_SECS)?);
        let scope = demo_scope(KrwVenue::Korbit);
        let client = KorbitReadClient::new(KorbitConfig::new(&srv.origin, test_creds()))?;

        let KrwObserved::Known(bal) = client
            .fetch_balances(&scope, &clock, deadline_5s()?)
            .await?
        else {
            return Err("expected bal".into());
        };
        assert_eq!(
            bal.entries.first().map(|e| e.locked.amount()),
            Some("2500".to_owned())
        );
        let e1 = client
            .fetch_balances(&scope, &clock, deadline_5s()?)
            .await?;
        assert!(
            matches!(e1, KrwObserved::Unknown { error } if error.kind == KrwErrorKind::InsufficientBalance)
        );
        let e2 = client
            .fetch_balances(&scope, &clock, deadline_5s()?)
            .await?;
        assert!(
            matches!(e2, KrwObserved::Unknown { error } if error.kind == KrwErrorKind::Authentication)
        );
        let e3 = client
            .fetch_balances(&scope, &clock, deadline_5s()?)
            .await?;
        assert!(
            matches!(e3, KrwObserved::Unknown { error } if error.kind == KrwErrorKind::RateLimited && error.raw_body.as_deref().is_some_and(|b| b.contains("RATE_LIMIT")))
        );
        assert!(client
            .fetch_open_orders(&scope, None, &clock, deadline_5s()?)
            .await
            .is_err());
        assert!(client
            .fetch_my_trades(&scope, None, None, None, &clock, deadline_5s()?)
            .await
            .is_err());
        let bad = KrwOrderLookup::by_client_order_id("BTC/KRW", "bad/slash");
        assert!(
            matches!(client.fetch_order(&scope, &bad, &clock, deadline_5s()?).await?, KrwObserved::Unknown { error } if error.kind == KrwErrorKind::InvalidOrder)
        );

        let reqs = srv.finish()?;
        let bal_req = reqs.first().ok_or("missing bal req")?;
        assert_eq!(bal_req.header("x-kapi-key"), Some(TEST_KEY));
        verify_korbit_wire_sig(&bal_req.raw_query, TEST_SECRET)
    })
}

#[test]
fn korbit_preflight_limit_only_tick_unavailable_and_bad_cid(
) -> Result<(), Box<dyn std::error::Error>> {
    run_async(async {
        let srv = MockKrwServer::start(vec![])?;
        let now = instant_at(BASE_UNIX_SECS)?;
        let clock = FixedClock(now);
        let scope = demo_scope(KrwVenue::Korbit);
        let policy = allow_policy(KrwVenue::Korbit, "5000000")?;
        let ledger = MemLedger::new();
        let write = KorbitOrderClient::new(KorbitConfig::new(&srv.origin, test_creds()))?;

        let im = make_intent("k-mkt", "BTC/KRW", OrderSide::Buy, 1);
        let rm = KrwNewOrderRequest::market("BTC/KRW", OrderSide::Buy, dec("10000")?);
        let apm = approval_for(&im, krw_order_fingerprint(&scope, &im, &rm)?, now);
        let gm = KrwWriteGuard {
            scope: &scope,
            intent_key: &im,
            policy: &policy,
            approval: &apm,
        };
        let r_mkt = write
            .submit_order(&gm, &rm, &ledger, &clock, deadline_5s()?)
            .await;
        assert_eq!(
            r_mkt,
            Err(KrwOrderError::PreSendRejected {
                reason: KRW_COIN_LIMIT_ONLY_REASON.to_owned()
            })
        );
        let r_noladder =
            KrwNewOrderRequest::limit("BTC/KRW", OrderSide::Buy, dec("0.01")?, dec("50000000")?);
        let res_nl = write
            .submit_order(&gm, &r_noladder, &ledger, &clock, deadline_5s()?)
            .await;
        assert_eq!(
            res_nl,
            Err(KrwOrderError::PreSendRejected {
                reason: "tick_unavailable".to_owned()
            })
        );
        let r_bad = r_noladder.with_client_order_id("slash/no");
        let res_b = write
            .submit_order(&gm, &r_bad, &ledger, &clock, deadline_5s()?)
            .await;
        assert_eq!(
            res_b,
            Err(KrwOrderError::PreSendRejected {
                reason: "invalid_korbit_client_order_id".to_owned()
            })
        );
        assert_eq!(write.live_write_calls(), 0);
        assert_eq!(srv.finish()?.len(), 0);
        Ok(())
    })
}

#[test]
fn korbit_submit_colon_sig_dup_unknown_cancel_and_reconcile(
) -> Result<(), Box<dyn std::error::Error>> {
    run_async(async {
        let srv = MockKrwServer::start(vec![
            json_ok(r#"{"success":true,"data":{"orderId":200}}"#),
            json_ok(
                r#"{"success":false,"error":{"code":400,"message":"DUPLICATE_CLIENT_ORDER_ID"}}"#,
            ),
            json_ok(r#"{"success":true}"#),
            json_ok(
                r#"{"success":true,"data":{"orderId":200,"clientOrderId":"qtx:01.a_b-2","symbol":"btc_krw","orderType":"limit","side":"buy","qty":"0.01","filledQty":"0.004","price":"50000000","status":"filled","createdAt":1788015600000}}"#,
            ),
        ])?;
        let now = instant_at(BASE_UNIX_SECS)?;
        let clock = FixedClock(now);
        let scope = demo_scope(KrwVenue::Korbit);
        let policy = allow_policy(KrwVenue::Korbit, "5000000")?;
        let ledger = MemLedger::new();
        let read = KorbitReadClient::new(KorbitConfig::new(&srv.origin, test_creds()))?;
        let write = KorbitOrderClient::new(KorbitConfig::new(&srv.origin, test_creds()))?;
        let ladder = KrwTickLadder::from_str_pairs(&[("0", "1"), ("1000000", "1000")])?;

        let i1 = make_intent("k-r1", "BTC/KRW", OrderSide::Buy, 1);
        let r1 =
            KrwNewOrderRequest::limit("BTC/KRW", OrderSide::Buy, dec("0.01")?, dec("50000000")?)
                .with_client_order_id("qtx:01.a_b-2")
                .with_tick_ladder(ladder.clone());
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
        assert!(
            matches!(o1, KrwOrderSubmitOutcome::Dispatched { outcome: KrwOrderDispatchOutcome::Accepted { ref order_id, .. }, .. } if order_id == "200")
        );

        assert_korbit_dup_unknown(&write, &scope, &policy, &ledger, &clock, now, ladder).await?;

        let ic = make_intent("k-c1", "BTC/KRW", OrderSide::Buy, 2);
        let rc = KrwCancelOrderRequest::new(i1.clone(), "BTC/KRW", "200");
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

        assert_korbit_reconcile(&read, &scope, i1, &ledger, &clock).await?;
        assert_eq!(write.live_write_calls(), 0);
        verify_korbit_write_reqs(&srv.finish()?)
    })
}

async fn assert_korbit_reconcile(
    read: &KorbitReadClient,
    scope: &quantus_connector::KrwScope,
    intent_key: quantus_connector::IntentKey,
    ledger: &MemLedger,
    clock: &FixedClock,
) -> Result<(), Box<dyn std::error::Error>> {
    let tgt = KrwReconcileTarget {
        intent_key,
        symbol: "BTC/KRW".to_owned(),
        client_order_id: "qtx:01.a_b-2".to_owned(),
        order_id: Some("200".to_owned()),
    };
    let Observed::Known(snap) = read
        .reconcile_order(scope, &tgt, ledger, clock, deadline_5s()?)
        .await?
    else {
        return Err("expected reconciled".into());
    };
    assert_eq!(snap.status, ReconcileStatus::Closed);
    assert_eq!(snap.cumulative_filled.value(), "0.004");
    assert_eq!(snap.confirmed_cancelled.value(), "0.006");
    assert_eq!(snap.open_remaining.value(), "0");
    Ok(())
}

fn verify_korbit_write_reqs(reqs: &[CapturedReq]) -> Result<(), Box<dyn std::error::Error>> {
    let post = reqs.first().ok_or("missing post")?;
    assert_eq!(post.method, "POST");
    assert_eq!(
        post.header("content-type"),
        Some("application/x-www-form-urlencoded")
    );
    assert!(post.body.contains("clientOrderId=qtx%3A01.a_b-2"));
    verify_korbit_wire_sig(&post.body, TEST_SECRET)?;
    let del = reqs.get(2).ok_or("missing del")?;
    assert_eq!(del.method, "DELETE");
    verify_korbit_wire_sig(&del.raw_query, TEST_SECRET)
}

async fn assert_korbit_dup_unknown(
    write: &KorbitOrderClient,
    scope: &quantus_connector::KrwScope,
    policy: &quantus_connector::KrwPolicySnapshot,
    ledger: &MemLedger,
    clock: &FixedClock,
    now: qb_types::time::UtcInstant,
    ladder: KrwTickLadder,
) -> Result<(), Box<dyn std::error::Error>> {
    let idup = make_intent("k-dup", "BTC/KRW", OrderSide::Buy, 1);
    let rdup = KrwNewOrderRequest::limit("BTC/KRW", OrderSide::Buy, dec("0.01")?, dec("50000000")?)
        .with_tick_ladder(ladder);
    let apd = approval_for(&idup, krw_order_fingerprint(scope, &idup, &rdup)?, now);
    let gd = KrwWriteGuard {
        scope,
        intent_key: &idup,
        policy,
        approval: &apd,
    };
    let od = write
        .submit_order(&gd, &rdup, ledger, clock, deadline_5s()?)
        .await?;
    assert!(matches!(
        od,
        KrwOrderSubmitOutcome::Dispatched {
            outcome: KrwOrderDispatchOutcome::Unknown { .. },
            ..
        }
    ));
    Ok(())
}
