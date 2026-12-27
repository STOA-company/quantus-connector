//! Offline loopback guarded write/cancel/reconcile tests for Upbit.
mod helpers;

use helpers::{submit_sample_upbit, verify_upbit_reconcile_and_wire};

use qb_types::time::FixedClock;
use quantus_connector::{
    krw_cancel_fingerprint, krw_order_fingerprint, parse_wire_decimal, KrwCancelOrderRequest,
    KrwCancelOutcome, KrwCancelSubmitOutcome, KrwErrorKind, KrwNewOrderRequest,
    KrwOrderDispatchOutcome, KrwOrderError, KrwOrderSubmitOutcome, KrwVenue, KrwWriteGuard,
    LedgerState, Mode, OrderSide, UpbitConfig, UpbitOrderClient, UpbitReadClient,
    KRW_COIN_LIMIT_ONLY_REASON,
};
use rust_decimal::Decimal;

use crate::{
    ledger::{allow_policy, approval_for, demo_scope, make_intent, MemLedger},
    server::{
        deadline_5s, instant_at, json_429, json_ok, json_status, run_async, test_creds,
        MockKrwServer, MockReply, BASE_UNIX_SECS,
    },
};

fn dec(s: &str) -> Result<Decimal, Box<dyn std::error::Error>> {
    parse_wire_decimal(s).ok_or_else(|| format!("bad decimal {s}").into())
}

#[test]
fn upbit_rejects_krw_market_orders_and_live_mode_preflight(
) -> Result<(), Box<dyn std::error::Error>> {
    run_async(async {
        let srv = MockKrwServer::start(vec![])?;
        let client = UpbitOrderClient::new(UpbitConfig::new(&srv.origin, test_creds()))?;
        let ledger = MemLedger::new();
        let now = instant_at(BASE_UNIX_SECS)?;
        let clock = FixedClock(now);
        let scope = demo_scope(KrwVenue::Upbit);
        let policy = allow_policy(KrwVenue::Upbit, "10000000")?;

        for side in [OrderSide::Buy, OrderSide::Sell] {
            let intent = make_intent("r-mkt", "BTC/KRW", side, 1);
            let req = KrwNewOrderRequest::market("BTC/KRW", side, dec("10000")?);
            let fp = krw_order_fingerprint(&scope, &intent, &req)?;
            let ap = approval_for(&intent, fp, now);
            let g = KrwWriteGuard {
                scope: &scope,
                intent_key: &intent,
                policy: &policy,
                approval: &ap,
            };
            assert_eq!(
                client
                    .submit_order(&g, &req, &ledger, &clock, deadline_5s()?)
                    .await,
                Err(KrwOrderError::PreSendRejected {
                    reason: KRW_COIN_LIMIT_ONLY_REASON.to_owned()
                })
            );
        }
        let mut live_scope = demo_scope(KrwVenue::Upbit);
        live_scope.mode = Mode::Live;
        let ik = make_intent("r-live", "BTC/KRW", OrderSide::Buy, 1);
        let rq =
            KrwNewOrderRequest::limit("BTC/KRW", OrderSide::Buy, dec("0.0001")?, dec("143251000")?);
        let fp = krw_order_fingerprint(&live_scope, &ik, &rq)?;
        let ap = approval_for(&ik, fp, now);
        let g = KrwWriteGuard {
            scope: &live_scope,
            intent_key: &ik,
            policy: &policy,
            approval: &ap,
        };
        assert!(matches!(
            client
                .submit_order(&g, &rq, &ledger, &clock, deadline_5s()?)
                .await,
            Err(KrwOrderError::PolicyRejected { .. })
        ));
        assert_eq!(client.live_write_calls(), 0);
        assert_eq!(srv.finish()?.len(), 0);
        Ok(())
    })
}

#[test]
fn upbit_preflight_rejects_bad_identifier_tick_step_and_min_notional(
) -> Result<(), Box<dyn std::error::Error>> {
    run_async(async {
        let srv = MockKrwServer::start(vec![])?;
        let client = UpbitOrderClient::new(UpbitConfig::new(&srv.origin, test_creds()))?;
        let ledger = MemLedger::new();
        let now = instant_at(BASE_UNIX_SECS)?;
        let clock = FixedClock(now);
        let scope = demo_scope(KrwVenue::Upbit);
        let policy = allow_policy(KrwVenue::Upbit, "10000000")?;
        let base_req =
            KrwNewOrderRequest::limit("BTC/KRW", OrderSide::Buy, dec("0.0001")?, dec("143251000")?);
        let intent = make_intent("r-bad", "BTC/KRW", OrderSide::Buy, 1);
        let fp = krw_order_fingerprint(&scope, &intent, &base_req)?;
        let ap = approval_for(&intent, fp, now);
        let guard = KrwWriteGuard {
            scope: &scope,
            intent_key: &intent,
            policy: &policy,
            approval: &ap,
        };
        let cases = [
            (
                base_req.clone().with_client_order_id("bad space"),
                "invalid_upbit_identifier",
            ),
            (
                KrwNewOrderRequest::limit(
                    "BTC/KRW",
                    OrderSide::Buy,
                    dec("0.0001")?,
                    dec("143251500")?,
                ),
                "price_tick_misaligned",
            ),
            (
                KrwNewOrderRequest::limit(
                    "BTC/KRW",
                    OrderSide::Buy,
                    dec("0.000100005")?,
                    dec("143251000")?,
                ),
                "quantity_step_misaligned",
            ),
            (
                KrwNewOrderRequest::limit(
                    "BTC/KRW",
                    OrderSide::Buy,
                    dec("0.00003")?,
                    dec("143251000")?,
                ),
                "below_min_notional",
            ),
        ];
        for (req, reason) in cases {
            assert_eq!(
                client
                    .submit_order(&guard, &req, &ledger, &clock, deadline_5s()?)
                    .await,
                Err(KrwOrderError::PreSendRejected {
                    reason: reason.to_owned()
                })
            );
        }
        assert_eq!(srv.finish()?.len(), 0);
        Ok(())
    })
}

#[test]
fn upbit_freezes_ambiguous_only() -> Result<(), Box<dyn std::error::Error>> {
    run_async(async {
        let srv = MockKrwServer::start(vec![
            json_status(500, r#"{"error":"boom"}"#),
            MockReply::DropTcp,
            json_429(
                r#"{"error":{"name":"too_many_requests","message":"burst"}}"#,
                "2",
            ),
            json_status(
                400,
                r#"{"error":{"name":"duplicated_identifier","message":"dup"}}"#,
            ),
            json_status(
                400,
                r#"{"error":{"name":"insufficient_funds_bid","message":"low krw"}}"#,
            ),
        ])?;
        let now = instant_at(BASE_UNIX_SECS)?;
        let clock = FixedClock(now);
        let scope = demo_scope(KrwVenue::Upbit);
        let policy = allow_policy(KrwVenue::Upbit, "10000000")?;
        let ledger = MemLedger::new();
        let client = UpbitOrderClient::new(UpbitConfig::new(&srv.origin, test_creds()))?;

        for (idx, round) in ["r-500", "r-drop", "r-429", "r-dup"].iter().enumerate() {
            let res =
                submit_sample_upbit(&client, &scope, &policy, &ledger, &clock, now, round).await?;
            if idx == 2 {
                assert!(matches!(
                    res,
                    KrwOrderSubmitOutcome::Dispatched {
                        outcome: KrwOrderDispatchOutcome::Rejected {
                            error_kind: KrwErrorKind::RateLimited,
                            ..
                        },
                        ..
                    }
                ));
                continue;
            }
            let KrwOrderSubmitOutcome::Dispatched {
                outcome: KrwOrderDispatchOutcome::Unknown { .. },
                ..
            } = res
            else {
                return Err(format!("expected Unknown for {round}").into());
            };
            let ik = make_intent(round, "BTC/KRW", OrderSide::Buy, 1);
            assert!(matches!(
                ledger.get(&ik).map(|r| r.state),
                Some(LedgerState::Unknown { .. })
            ));
        }
        let rej =
            submit_sample_upbit(&client, &scope, &policy, &ledger, &clock, now, "r-rej").await?;
        assert!(matches!(
            rej,
            KrwOrderSubmitOutcome::Dispatched {
                outcome: KrwOrderDispatchOutcome::Rejected {
                    error_kind: KrwErrorKind::InsufficientBalance,
                    ..
                },
                ..
            }
        ));
        assert_eq!(client.live_write_calls(), 0);
        assert_eq!(srv.finish()?.len(), 5);
        Ok(())
    })
}

#[test]
fn upbit_submit_replay_cancel_pending_and_reconcile_conservation(
) -> Result<(), Box<dyn std::error::Error>> {
    run_async(async {
        let srv = MockKrwServer::start(vec![
            json_status(
                201,
                r#"{"uuid":"up-ord-1","identifier":"id-ok.1","state":"wait"}"#,
            ),
            json_ok(r#"{"uuid":"up-ord-1","identifier":"id-ok.1","state":"cancel"}"#),
            json_ok(
                r#"{"uuid":"up-ord-1","identifier":"id-ok.1","market":"KRW-BTC","side":"bid","ord_type":"limit","price":"100000000","volume":"0.001","executed_volume":"0.0004","remaining_volume":"0.0006","state":"cancel","created_at":"2026-08-30T09:00:00+09:00","trades":[{"uuid":"t-1","price":"100000000","volume":"0.0004","funds":"40000"}]}"#,
            ),
        ])?;
        let now = instant_at(BASE_UNIX_SECS)?;
        let clock = FixedClock(now);
        let scope = demo_scope(KrwVenue::Upbit);
        let policy = allow_policy(KrwVenue::Upbit, "10000000")?;
        let ledger = MemLedger::new();
        let write = UpbitOrderClient::new(UpbitConfig::new(&srv.origin, test_creds()))?;
        let read = UpbitReadClient::new(UpbitConfig::new(&srv.origin, test_creds()))?;

        let i1 = make_intent("r1", "BTC/KRW", OrderSide::Buy, 1);
        let r1 =
            KrwNewOrderRequest::limit("BTC/KRW", OrderSide::Buy, dec("0.001")?, dec("100000000")?)
                .with_client_order_id("id-ok.1");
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
        let rep = write
            .submit_order(&g1, &r1, &ledger, &clock, deadline_5s()?)
            .await?;
        assert!(matches!(rep, KrwOrderSubmitOutcome::AlreadyRecorded { .. }));

        let ic = make_intent("r1-cancel", "BTC/KRW", OrderSide::Buy, 2);
        let rc = KrwCancelOrderRequest::new(i1.clone(), "BTC/KRW", "up-ord-1");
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

        verify_upbit_reconcile_and_wire(&read, &scope, i1, &ledger, &clock, srv).await?;
        assert_eq!(write.live_write_calls(), 0);
        Ok(())
    })
}

#[test]
fn upbit_ledger_persist_failure_returns_unknown() -> Result<(), Box<dyn std::error::Error>> {
    run_async(async {
        let srv = MockKrwServer::start(vec![json_status(
            201,
            r#"{"uuid":"u-persist","identifier":"id-p1","state":"wait"}"#,
        )])?;
        let now = instant_at(BASE_UNIX_SECS)?;
        let clock = FixedClock(now);
        let scope = demo_scope(KrwVenue::Upbit);
        let policy = allow_policy(KrwVenue::Upbit, "10000000")?;
        let ledger = MemLedger::new();
        ledger.set_fail_record_outcome(true);
        let write = UpbitOrderClient::new(UpbitConfig::new(&srv.origin, test_creds()))?;
        let ik = make_intent("r-pf", "BTC/KRW", OrderSide::Buy, 1);
        let rq =
            KrwNewOrderRequest::limit("BTC/KRW", OrderSide::Buy, dec("0.001")?, dec("100000000")?)
                .with_client_order_id("id-p1");
        let fp = krw_order_fingerprint(&scope, &ik, &rq)?;
        let ap = approval_for(&ik, fp, now);
        let g = KrwWriteGuard {
            scope: &scope,
            intent_key: &ik,
            policy: &policy,
            approval: &ap,
        };
        assert!(matches!(
            write
                .submit_order(&g, &rq, &ledger, &clock, deadline_5s()?)
                .await?,
            KrwOrderSubmitOutcome::Dispatched {
                outcome: KrwOrderDispatchOutcome::Unknown { .. },
                record: None,
                ..
            }
        ));
        assert_eq!(srv.finish()?.len(), 1);
        Ok(())
    })
}

#[test]
fn upbit_client_key_hash_and_minimum_rejection_are_stable() -> Result<(), Box<dyn std::error::Error>>
{
    assert_eq!(
        quantus_connector::upbit_client_order_id("run-1:20261212:1").as_deref(),
        Some("qaea05c0116d3930fa6e192c84309ff1")
    );
    run_async(async {
        let srv = MockKrwServer::start(vec![json_status(
            400,
            r#"{"error":{"name":"under_min_total_bid"}}"#,
        )])?;
        let now = instant_at(BASE_UNIX_SECS)?;
        let clock = FixedClock(now);
        let scope = demo_scope(KrwVenue::Upbit);
        let ledger = MemLedger::new();
        let policy = allow_policy(KrwVenue::Upbit, "10000000")?;
        let client = UpbitOrderClient::new(UpbitConfig::new(&srv.origin, test_creds()))?;
        let result =
            submit_sample_upbit(&client, &scope, &policy, &ledger, &clock, now, "minimum").await?;
        assert!(matches!(
            result,
            KrwOrderSubmitOutcome::Dispatched {
                outcome: KrwOrderDispatchOutcome::Rejected { .. },
                ..
            }
        ));
        assert!(matches!(
            ledger
                .get(&make_intent("minimum", "BTC/KRW", OrderSide::Buy, 1))
                .map(|r| r.state),
            Some(LedgerState::Rejected { .. })
        ));
        assert_eq!(srv.finish()?.len(), 1);
        Ok(())
    })
}
