//! Upbit, Bithumb, and Korbit guarded writes against loopback mocks: signing, refusals, and acks.
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hmac::{Hmac, Mac};
use qb_types::{Currency, Money};
use quantus_connector::{
    krw_cancel_fingerprint, krw_order_fingerprint, sha512_hex, ApprovalRecord, BithumbConfig,
    BithumbOrderClient, IntentKey, KorbitConfig, KorbitOrderClient, KrwCancelOrderRequest,
    KrwCancelSubmitOutcome, KrwNewOrderRequest, KrwOrderDispatchOutcome, KrwOrderError,
    KrwOrderSubmitOutcome, KrwPolicySnapshot, KrwTickLadder, KrwVenue, KrwWriteGuard, Market, Mode,
    OrderSide, PayloadFingerprint, Product, UpbitConfig, UpbitOrderClient,
    KRW_COIN_LIMIT_ONLY_REASON,
};
use serde_json::{json, Value};
use sha2::Sha256;

use crate::{
    krw_reconcile_tests::{creds, scope, wrap, VENUES},
    support::{
        accepted_buy, at, clock, deadline, dec, intent, run, Boxed, Ledger, Mock, TestResult,
        Violations, ACCOUNT, API_KEY, API_SECRET, NOW_SECS,
    },
};

fn policy(venue: KrwVenue) -> Boxed<KrwPolicySnapshot> {
    Ok(KrwPolicySnapshot {
        account_id: ACCOUNT.to_owned(),
        venue,
        market: Market::Crypto,
        product: Product::Spot,
        mode: Mode::Demo,
        allow_orders: true,
        dry_run: false,
        revoked: false,
        generation: 1,
        max_notional: Money::parse("5000000", Currency::new("KRW")?)?,
        expires_at: at(NOW_SECS + 600)?,
    })
}

fn approval(key: &IntentKey, fingerprint: PayloadFingerprint) -> Boxed<ApprovalRecord> {
    Ok(ApprovalRecord {
        intent_key: key.clone(),
        fingerprint,
        generation: 1,
        approval_ref: "apr-test".to_owned(),
        approved_at: at(NOW_SECS)?,
    })
}

type Submit = Result<KrwOrderSubmitOutcome, KrwOrderError>;

/// Submits `request` and returns the outcome plus the raw requests that reached the mock.
async fn submit(
    venue: KrwVenue,
    request: KrwNewOrderRequest,
    reply: Value,
) -> Boxed<(Submit, Vec<String>)> {
    let srv = Mock::ok(vec![reply])?;
    let (sc, clk, dl) = (scope(venue), clock()?, deadline()?);
    let key = intent("BTC/KRW", OrderSide::Buy, 1);
    let (pol, appr) = (
        policy(venue)?,
        approval(&key, krw_order_fingerprint(&sc, &key, &request)?)?,
    );
    let guard = KrwWriteGuard {
        scope: &sc,
        intent_key: &key,
        policy: &pol,
        approval: &appr,
    };
    let ledger = Ledger::default();
    let out = match venue {
        KrwVenue::Upbit => {
            UpbitOrderClient::new(UpbitConfig::new(&srv.origin, creds()))?
                .submit_order(&guard, &request, &ledger, &clk, dl)
                .await
        }
        KrwVenue::Bithumb => {
            BithumbOrderClient::new(BithumbConfig::new(&srv.origin, creds()))?
                .submit_order(&guard, &request, &ledger, &clk, dl)
                .await
        }
        KrwVenue::Korbit => {
            KorbitOrderClient::new(KorbitConfig::new(&srv.origin, creds()))?
                .submit_order(&guard, &request, &ledger, &clk, dl)
                .await
        }
    };
    Ok((out, srv.requests()))
}

/// A valid 0.001 BTC at 50,000,000 KRW limit buy; Korbit has no static ladder so one is supplied.
fn valid(venue: KrwVenue, qty: &str, price: &str) -> Boxed<KrwNewOrderRequest> {
    let request = KrwNewOrderRequest::limit("BTC/KRW", OrderSide::Buy, dec(qty)?, dec(price)?)
        .with_client_order_id("cid-1");
    Ok(if venue == KrwVenue::Korbit {
        request.with_tick_ladder(KrwTickLadder::from_str_pairs(&[("0", "1000")])?)
    } else {
        request
    })
}

fn ack(venue: KrwVenue, cid: &str) -> Value {
    match venue {
        KrwVenue::Upbit => json!({"uuid":"ord-1","identifier":cid}),
        KrwVenue::Bithumb => json!({"order_id":"ord-1","client_order_id":cid}),
        KrwVenue::Korbit => wrap(venue, json!({"orderId":"ord-1","clientOrderId":cid})),
    }
}

fn dispatched(out: &Submit) -> Option<&KrwOrderDispatchOutcome> {
    match out {
        Ok(KrwOrderSubmitOutcome::Dispatched { outcome, .. }) => Some(outcome),
        Ok(KrwOrderSubmitOutcome::AlreadyRecorded { .. }) | Err(_) => None,
    }
}

#[test]
fn create_ack_for_another_client_order_id_stays_unknown() -> TestResult {
    run(async {
        let mut bad = Violations::default();
        for venue in VENUES {
            let request = valid(venue, "0.001", "50000000")?;
            let (own, sent) = submit(venue, request.clone(), ack(venue, "cid-1")).await?;
            bad.check(
                format!("{venue:?} own ack: {own:?}"),
                sent.len() == 1
                    && matches!(
                        dispatched(&own),
                        Some(KrwOrderDispatchOutcome::Accepted { .. })
                    ),
            );
            let (other, _) = submit(venue, request, ack(venue, "cid-2")).await?;
            bad.check(
                format!("{venue:?} other ack: {other:?}"),
                matches!(
                    dispatched(&other),
                    Some(KrwOrderDispatchOutcome::Unknown { .. })
                ),
            );
        }
        bad.finish()
    })
}

#[test]
fn unsafe_sizes_ticks_and_notionals_never_reach_the_wire() -> TestResult {
    run(async {
        let mut bad = Violations::default();
        for venue in VENUES {
            let cases = [
                ("0", "50000000"),
                ("-0.001", "50000000"),
                ("0.001", "0"),
                ("0.001", "-50000000"),
                ("0.001", "50000001"),
                ("0.000000001", "50000000"),
                ("0.00001", "50000000"),
                ("79228162514264337593543950335", "50000000"),
            ];
            for (qty, price) in cases {
                let request = valid(venue, qty, price)?;
                let (out, sent) = submit(venue, request, ack(venue, "cid-1")).await?;
                bad.check(
                    format!("{venue:?} {qty}@{price}: {out:?}"),
                    sent.is_empty() && matches!(out, Err(KrwOrderError::PreSendRejected { .. })),
                );
            }
            // A caller override of zero or less would switch the minimum-notional check off.
            if venue != KrwVenue::Upbit {
                for floor in ["0", "-1"] {
                    let request =
                        valid(venue, "0.00001", "50000000")?.with_min_notional(dec(floor)?);
                    let (out, sent) = submit(venue, request, ack(venue, "cid-1")).await?;
                    bad.check(
                        format!("{venue:?} min_notional={floor}: {out:?}"),
                        sent.is_empty()
                            && matches!(out, Err(KrwOrderError::PreSendRejected { .. })),
                    );
                }
            }
            let budget = KrwNewOrderRequest::market("BTC/KRW", OrderSide::Buy, dec("50000")?);
            let (out, sent) = submit(venue, budget, ack(venue, "cid-1")).await?;
            bad.check(
                format!("{venue:?} KRW budget buy: {out:?}"),
                sent.is_empty()
                    && matches!(&out, Err(KrwOrderError::PreSendRejected { reason })
                        if reason == KRW_COIN_LIMIT_ONLY_REASON),
            );
        }
        bad.finish()
    })
}

#[test]
fn cancel_naming_another_client_order_id_never_reaches_the_wire() -> TestResult {
    run(async {
        let mut bad = Violations::default();
        for venue in VENUES {
            for (cid, allowed) in [("cid-1", true), ("cid-2", false)] {
                let srv = Mock::ok(vec![ack(venue, cid)])?;
                let (sc, clk, dl) = (scope(venue), clock()?, deadline()?);
                let parent = accepted_buy("BTC/KRW", "KRW", "0.001", "ord-1")?;
                let key = intent("BTC/KRW", OrderSide::Buy, 2);
                let mut request =
                    KrwCancelOrderRequest::new(parent.intent_key.clone(), "BTC/KRW", "ord-1");
                request.client_order_id = Some(cid.to_owned());
                let (pol, appr) = (
                    policy(venue)?,
                    approval(&key, krw_cancel_fingerprint(&sc, &key, &request)?)?,
                );
                let guard = KrwWriteGuard {
                    scope: &sc,
                    intent_key: &key,
                    policy: &pol,
                    approval: &appr,
                };
                let ledger = Ledger::seeded(parent);
                let out = match venue {
                    KrwVenue::Upbit => {
                        UpbitOrderClient::new(UpbitConfig::new(&srv.origin, creds()))?
                            .cancel_order(&guard, &request, &ledger, &clk, dl)
                            .await
                    }
                    KrwVenue::Bithumb => {
                        BithumbOrderClient::new(BithumbConfig::new(&srv.origin, creds()))?
                            .cancel_order(&guard, &request, &ledger, &clk, dl)
                            .await
                    }
                    KrwVenue::Korbit => {
                        KorbitOrderClient::new(KorbitConfig::new(&srv.origin, creds()))?
                            .cancel_order(&guard, &request, &ledger, &clk, dl)
                            .await
                    }
                };
                let sent = srv.requests().len();
                let reached =
                    sent == 1 && matches!(out, Ok(KrwCancelSubmitOutcome::Dispatched { .. }));
                let refused =
                    sent == 0 && matches!(out, Err(KrwOrderError::PreSendRejected { .. }));
                bad.check(
                    format!("{venue:?} {cid}: {out:?}"),
                    if allowed { reached } else { refused },
                );
            }
        }
        bad.finish()
    })
}

fn hmac_sha256(message: &str) -> Boxed<Vec<u8>> {
    let mut mac = Hmac::<Sha256>::new_from_slice(API_SECRET.as_bytes())?;
    mac.update(message.as_bytes());
    Ok(mac.finalize().into_bytes().to_vec())
}

/// Recomputes each venue's signature from the bytes that arrived, never from the request struct.
#[test]
fn signatures_cover_the_exact_body_that_was_sent() -> TestResult {
    run(async {
        for venue in VENUES {
            let request = valid(venue, "0.001", "50000000")?;
            let (_, sent) = submit(venue, request, ack(venue, "cid-1")).await?;
            let raw = sent.first().ok_or("no request")?;
            let (head, body) = raw.split_once("\r\n\r\n").ok_or("no body")?;
            assert!(!raw.contains(API_SECRET), "{venue:?} sent the secret");
            if venue == KrwVenue::Korbit {
                let (message, signature) = body.rsplit_once("&signature=").ok_or("unsigned")?;
                assert_eq!(signature, hex::encode(hmac_sha256(message)?));
                assert!(message.ends_with(&format!("&timestamp={}", NOW_SECS * 1000)));
                assert!(head.contains(API_KEY));
                continue;
            }
            let token = head
                .lines()
                .find_map(|line| line.split_once("Bearer "))
                .map(|(_, token)| token)
                .ok_or("no bearer token")?;
            let (signed, signature) = token.rsplit_once('.').ok_or("malformed jwt")?;
            assert_eq!(
                URL_SAFE_NO_PAD.decode(signature)?,
                hmac_sha256(signed)?,
                "{venue:?}"
            );
            let (_, claims) = signed.split_once('.').ok_or("malformed jwt")?;
            let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims)?)?;
            // The hash input follows the body's own field order.
            let type_key = if venue == KrwVenue::Upbit {
                "ord_type"
            } else {
                "order_type"
            };
            let cid_key = if venue == KrwVenue::Upbit {
                "identifier"
            } else {
                "client_order_id"
            };
            let fields = ["market", "side", type_key, "volume", "price", cid_key];
            let parsed: Value = serde_json::from_str(body)?;
            let mut pairs = Vec::new();
            for key in fields {
                let value = parsed.get(key).and_then(Value::as_str).ok_or(key)?;
                let position = body.find(&format!("\"{key}\"")).ok_or(key)?;
                pairs.push((position, format!("{key}={value}")));
            }
            pairs.sort();
            let query: Vec<String> = pairs.into_iter().map(|(_, pair)| pair).collect();
            assert_eq!(
                claims.get("query_hash").and_then(Value::as_str),
                Some(sha512_hex(&query.join("&")).as_str()),
                "{venue:?}"
            );
            assert_eq!(
                claims.get("query_hash_alg").and_then(Value::as_str),
                Some("SHA512")
            );
        }
        Ok(())
    })
}
