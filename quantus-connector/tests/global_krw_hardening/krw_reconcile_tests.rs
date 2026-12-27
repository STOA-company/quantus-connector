//! Upbit, Bithumb, and Korbit reconcile: a wrong, malformed, or overfilled reply is never trusted.
use qb_types::{Observed, Secret};
use quantus_connector::{
    krw_order_fingerprint, BithumbConfig, BithumbReadClient, KorbitConfig, KorbitReadClient,
    KrwCredentials, KrwNewOrderRequest, KrwReconcileTarget, KrwScope, KrwVenue, LedgerRecord, Mode,
    OrderSide, ReconcileSnapshot, ReconcileStatus, UpbitConfig, UpbitReadClient,
};
use serde_json::{json, Value};

use crate::support::{
    accepted_buy, clock, deadline, dec, run, with, Boxed, Ledger, Mock, TestResult, Violations,
    ACCOUNT, API_KEY, API_SECRET,
};

pub const VENUES: [KrwVenue; 3] = [KrwVenue::Upbit, KrwVenue::Bithumb, KrwVenue::Korbit];

pub fn creds() -> KrwCredentials {
    KrwCredentials::new(
        Secret::new(API_KEY.to_owned()),
        Secret::new(API_SECRET.to_owned()),
    )
}

pub fn scope(venue: KrwVenue) -> KrwScope {
    KrwScope::spot(venue, ACCOUNT, Mode::Demo, "req-test")
}

/// Cancelled BTC/KRW buy of 1 with 0.4 filled, in the venue's own field names.
fn cancelled_order(venue: KrwVenue) -> Value {
    if venue == KrwVenue::Korbit {
        json!({"orderId":"ord-1","symbol":"btc_krw","side":"buy","orderType":"limit",
            "price":"50000000","qty":"1","filledQty":"0.4","status":"canceled"})
    } else {
        json!({"uuid":"ord-1","identifier":"cid-1","market":"KRW-BTC","side":"bid","ord_type":"limit",
            "price":"50000000","volume":"1","executed_volume":"0.4","remaining_volume":"0.6",
            "state":"cancel","trades":[fill("t1", "0.4")]})
    }
}

fn fill(id: &str, volume: &str) -> Value {
    json!({"uuid":id,"market":"KRW-BTC","price":"50000000","volume":volume,"funds":"1"})
}

pub fn wrap(venue: KrwVenue, order: Value) -> Value {
    if venue == KrwVenue::Korbit {
        json!({"success":true,"data":order})
    } else {
        order
    }
}

/// Reconciles `reply` against `record`, returning the observation and whether anything was saved.
async fn reconcile(
    venue: KrwVenue,
    reply: Value,
    record: LedgerRecord,
) -> Boxed<(Observed<ReconcileSnapshot>, bool)> {
    let srv = Mock::ok(vec![wrap(venue, reply)])?;
    let before = record.reconciled.clone();
    let target = KrwReconcileTarget {
        intent_key: record.intent_key.clone(),
        symbol: "BTC/KRW".to_owned(),
        client_order_id: record.client_order_id.clone(),
        order_id: None,
    };
    let ledger = Ledger::seeded(record);
    let (sc, clk, dl) = (scope(venue), clock()?, deadline()?);
    let out = match venue {
        KrwVenue::Upbit => {
            UpbitReadClient::new(UpbitConfig::new(&srv.origin, creds()))?
                .reconcile_order(&sc, &target, &ledger, &clk, dl)
                .await?
        }
        KrwVenue::Bithumb => {
            BithumbReadClient::new(BithumbConfig::new(&srv.origin, creds()))?
                .reconcile_order(&sc, &target, &ledger, &clk, dl)
                .await?
        }
        KrwVenue::Korbit => {
            KorbitReadClient::new(KorbitConfig::new(&srv.origin, creds()))?
                .reconcile_order(&sc, &target, &ledger, &clk, dl)
                .await?
        }
    };
    let saved = ledger.get(&target.intent_key).and_then(|r| r.reconciled) != before;
    Ok((out, saved))
}

/// Accepted 1 BTC buy at 50,000,000 KRW. Upbit re-derives the stored fingerprint, so it is real.
fn parent(venue: KrwVenue) -> Boxed<LedgerRecord> {
    let mut record = accepted_buy("BTC/KRW", "KRW", "1", "ord-1")?;
    let request = KrwNewOrderRequest::limit("BTC/KRW", OrderSide::Buy, dec("1")?, dec("50000000")?)
        .with_client_order_id(&record.client_order_id);
    record.fingerprint = krw_order_fingerprint(&scope(venue), &record.intent_key, &request)?;
    Ok(record)
}

#[test]
fn partial_cancel_is_conserved_on_every_krw_venue() -> TestResult {
    run(async {
        for venue in VENUES {
            let (out, saved) = reconcile(venue, cancelled_order(venue), parent(venue)?).await?;
            let Observed::Known(snap) = out else {
                return Err(format!("{venue:?}: {out:?}").into());
            };
            assert_eq!(snap.cumulative_filled.value(), "0.4", "{venue:?}");
            assert_eq!(snap.confirmed_cancelled.value(), "0.6", "{venue:?}");
            assert_eq!(snap.open_remaining.value(), "0", "{venue:?}");
            assert_eq!(snap.status, ReconcileStatus::Closed);
            assert!(saved, "{venue:?}");
        }
        Ok(())
    })
}

#[test]
fn malformed_mismatched_or_overfilled_replies_are_refused() -> TestResult {
    let v1 = [
        ("executed_volume", None),
        ("executed_volume", Some(json!("abc"))),
        ("executed_volume", Some(json!("-0.1"))),
        ("executed_volume", Some(json!("1.5"))),
        ("executed_volume", Some(json!("0_4"))),
        ("remaining_volume", Some(json!("0.9"))),
        ("remaining_volume", Some(json!("x"))),
        ("remaining_volume", Some(json!(""))),
        ("remaining_volume", Some(json!("   "))),
        ("volume", None),
        ("volume", Some(json!("79228162514264337593543950336"))),
        ("market", Some(json!("KRW-ETH"))),
        ("side", Some(json!("ask"))),
        ("uuid", Some(json!("ord-2"))),
        ("ord_type", Some(json!("price"))),
        ("ord_type", Some(json!("market"))),
        ("trades", Some(json!({"uuid":"t1"}))),
        ("trades", Some(json!([fill("t1", "x")]))),
        ("trades", Some(json!([fill("t1", "0.3")]))),
        (
            "trades",
            Some(json!([fill("t1", "0.4"), fill("t1", "0.1")])),
        ),
    ];
    let korbit = [
        ("filledQty", None),
        ("filledQty", Some(json!("abc"))),
        ("filledQty", Some(json!("-0.1"))),
        ("filledQty", Some(json!("1.5"))),
        ("qty", None),
        ("symbol", Some(json!("eth_krw"))),
        ("side", Some(json!("sell"))),
        ("orderId", Some(json!("ord-2"))),
        ("orderType", Some(json!("market"))),
        ("status", Some(json!("brandNewStatus"))),
    ];
    run(async {
        let mut bad = Violations::default();
        for venue in VENUES {
            let cases = if venue == KrwVenue::Korbit {
                &korbit[..]
            } else {
                &v1[..]
            };
            for (key, value) in cases {
                let label = format!("{venue:?} {key}={value:?}");
                let reply = with(&cancelled_order(venue), key, value.clone());
                let (out, saved) = reconcile(venue, reply, parent(venue)?).await?;
                bad.refused(&label, &out);
                bad.check(format!("{label} saved"), !saved);
            }
        }
        bad.finish()
    })
}

/// `price` (KRW budget) buys report money, not coins, so they can never close a coin intent.
#[test]
fn krw_budget_market_buy_never_reconciles_as_a_coin_order() -> TestResult {
    run(async {
        let mut bad = Violations::default();
        for venue in VENUES {
            let reply = if venue == KrwVenue::Korbit {
                json!({"orderId":"ord-1","symbol":"btc_krw","side":"buy","orderType":"market",
                    "amt":"50000","filledAmt":"50000","filledQty":"1","status":"filled"})
            } else {
                json!({"uuid":"ord-1","identifier":"cid-1","market":"KRW-BTC","side":"bid","ord_type":"price",
                    "price":"50000","volume":null,"executed_volume":"1","state":"done",
                    "trades":[fill("t1", "1")]})
            };
            let (out, saved) = reconcile(venue, reply, parent(venue)?).await?;
            bad.refused(format!("{venue:?}"), &out);
            bad.check(format!("{venue:?} saved"), !saved);
        }
        bad.finish()
    })
}

#[test]
fn a_later_read_cannot_shrink_fills_or_resize_the_order() -> TestResult {
    run(async {
        let mut bad = Violations::default();
        for venue in VENUES {
            let (first, _) = reconcile(venue, cancelled_order(venue), parent(venue)?).await?;
            let Observed::Known(snap) = first else {
                return Err(format!("{venue:?}: {first:?}").into());
            };
            let mut record = parent(venue)?;
            record.reconciled = Some(snap);
            let (qty, filled) = if venue == KrwVenue::Korbit {
                ("qty", "filledQty")
            } else {
                ("volume", "executed_volume")
            };
            let base = with(&cancelled_order(venue), "trades", None);
            let base = with(&base, "remaining_volume", None);
            for (label, reply) in [
                ("shrunk fill", with(&base, filled, Some(json!("0.1")))),
                ("resized", with(&base, qty, Some(json!("0.8")))),
            ] {
                let (out, saved) = reconcile(venue, reply, record.clone()).await?;
                bad.refused(format!("{venue:?} {label}"), &out);
                bad.check(format!("{venue:?} {label} saved"), !saved);
            }
        }
        bad.finish()
    })
}

/// Empty/blank `remaining_volume` on a cancel reply must fail closed (`Unknown`,
/// never saved), while valid non-negative decimals (`"0"`, `"0.5"`) remain accepted.
#[test]
fn empty_or_blank_remaining_volume_fails_closed_while_valid_decimals_pass() -> TestResult {
    run(async {
        let mut bad = Violations::default();
        for venue in [KrwVenue::Upbit, KrwVenue::Bithumb] {
            for blank in ["", "   ", "\t"] {
                let reply = with(
                    &cancelled_order(venue),
                    "remaining_volume",
                    Some(json!(blank)),
                );
                let (out, saved) = reconcile(venue, reply, parent(venue)?).await?;
                let label = format!("{venue:?} remaining_volume={blank:?}");
                bad.refused(&label, &out);
                bad.check(format!("{label} saved"), !saved);
            }
            for valid in ["0", "0.5"] {
                let reply = with(
                    &cancelled_order(venue),
                    "remaining_volume",
                    Some(json!(valid)),
                );
                let (out, saved) = reconcile(venue, reply, parent(venue)?).await?;
                let label = format!("{venue:?} remaining_volume={valid:?}");
                bad.check(
                    format!("{label}: {out:?}"),
                    saved
                        && matches!(
                            &out,
                            Observed::Known(s)
                                if s.cumulative_filled.value() == "0.4"
                                    && s.confirmed_cancelled.value() == "0.6"
                                    && s.open_remaining.value() == "0"
                                    && s.status == ReconcileStatus::Closed
                        ),
                );
            }
        }
        bad.finish()
    })
}
