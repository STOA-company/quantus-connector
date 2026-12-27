//! Offline loopback read/error parity tests for Upbit.
use qb_types::time::FixedClock;
use quantus_connector::{
    parse_wire_decimal, sha512_hex, AmountStepScope, JwtAlg, KrwCandleWindow, KrwErrorKind,
    KrwJson, KrwObserved, KrwOrderLookup, KrwTimeframe, KrwVenue, UpbitConfig, UpbitReadClient,
};
use rust_decimal::Decimal;

use crate::{
    ledger::demo_scope,
    server::{
        deadline_5s, instant_at, json_429, json_ok, json_status, run_async, test_creds,
        verify_bearer_jwt, MockKrwServer, BASE_UNIX_SECS, TEST_KEY, TEST_SECRET,
    },
};

fn dec(s: &str) -> Result<Decimal, Box<dyn std::error::Error>> {
    parse_wire_decimal(s).ok_or_else(|| format!("bad decimal {s}").into())
}

#[test]
fn upbit_markets_rules_ticker_and_utc_candles() -> Result<(), Box<dyn std::error::Error>> {
    run_async(async {
        let srv = MockKrwServer::start(vec![
            json_ok(
                r#"[{"market":"KRW-BTC","market_event":{"warning":true}},{"market":"BTC-ETH"}]"#,
            ),
            json_ok(
                r#"[{"market":"KRW-BTC","trade_price":108580000.0,"high_price":108838000.0,"low_price":108360000.0,"acc_trade_volume_24h":429.38712474,"acc_trade_price_24h":46438901365.86302,"timestamp":1788064001128}]"#,
            ),
            json_ok(
                r#"[{"candle_date_time_utc":"2026-08-25T00:00:00","opening_price":100,"high_price":110,"low_price":90,"trade_price":105,"candle_acc_trade_volume":1.5,"timestamp":999},{"candle_date_time_utc":"2026-08-24T00:00:00","opening_price":95,"high_price":102,"low_price":94,"trade_price":100,"candle_acc_trade_volume":2.0,"timestamp":888}]"#,
            ),
        ])?;
        let clock = FixedClock(instant_at(BASE_UNIX_SECS)?);
        let scope = demo_scope(KrwVenue::Upbit);
        let client = UpbitReadClient::new(UpbitConfig::new(&srv.origin, test_creds()))?;

        let KrwObserved::Known(markets) = client
            .fetch_markets(&scope, None, &clock, deadline_5s()?)
            .await?
        else {
            return Err("expected known markets".into());
        };
        let btc = markets.first().ok_or("missing btc")?;
        assert!(btc.active && btc.warning);
        assert_eq!(btc.amount_step, None);
        assert_eq!(btc.effective_limit_qty_step(), Some(dec("0.00000001")?));
        let rules = btc.public_rules.as_ref().ok_or("missing rules")?;
        assert_eq!(
            rules.amount_step_scope,
            Some(AmountStepScope::MarketBuyFill)
        );
        assert_eq!(markets.get(1).and_then(|m| m.public_rules.as_ref()), None);

        let KrwObserved::Known(quote) = client
            .fetch_ticker(&scope, "BTC/KRW", &clock, deadline_5s()?)
            .await?
        else {
            return Err("expected known ticker".into());
        };
        assert_eq!(quote.price.amount(), "108580000");
        assert_eq!(quote.bid, None);

        let win = KrwCandleWindow {
            since_ms: None,
            until_ms: Some(1_787_583_599_999),
            limit: 2,
        };
        let KrwObserved::Known(candles) = client
            .fetch_candles(
                &scope,
                "BTC/KRW",
                KrwTimeframe::D1,
                win,
                &clock,
                deadline_5s()?,
            )
            .await?
        else {
            return Err("expected known candles".into());
        };
        assert!(candles.first().map(|c| c.timestamp_ms) < candles.get(1).map(|c| c.timestamp_ms));
        let reqs = srv.finish()?;
        assert!(reqs.get(2).is_some_and(|r| r.raw_query.contains('Z')));
        Ok(())
    })
}

#[test]
fn upbit_balance_signs_hs256_and_hs512_without_timestamp() -> Result<(), Box<dyn std::error::Error>>
{
    run_async(async {
        let srv = MockKrwServer::start(vec![
            json_ok(
                r#"[{"currency":"KRW","balance":"100000.5","locked":"5000"},{"currency":"ZERO","balance":"0","locked":"0"}]"#,
            ),
            json_ok(r#"[{"currency":"BTC","balance":"0.25","locked":"0"}]"#),
        ])?;
        let clock = FixedClock(instant_at(BASE_UNIX_SECS)?);
        let scope = demo_scope(KrwVenue::Upbit);
        let c256 = UpbitReadClient::new(UpbitConfig::new(&srv.origin, test_creds()))?;
        let KrwObserved::Known(bal) = c256.fetch_balances(&scope, &clock, deadline_5s()?).await?
        else {
            return Err("expected balance".into());
        };
        assert_eq!(bal.entries.len(), 1);
        let c512 = UpbitReadClient::new(
            UpbitConfig::new(&srv.origin, test_creds()).with_jwt_alg(JwtAlg::Hs512),
        )?;
        assert!(matches!(
            c512.fetch_balances(&scope, &clock, deadline_5s()?).await?,
            KrwObserved::Known(_)
        ));
        let reqs = srv.finish()?;
        let p256 = verify_bearer_jwt(reqs.first().ok_or("missing req 0")?, TEST_SECRET, "HS256")?;
        assert_eq!(
            p256.get("access_key").and_then(KrwJson::as_str),
            Some(TEST_KEY)
        );
        assert!(p256.get("timestamp").is_none());
        assert!(p256.get("query_hash").is_none());
        verify_bearer_jwt(reqs.get(1).ok_or("missing req 1")?, TEST_SECRET, "HS512")?;
        Ok(())
    })
}

#[test]
fn upbit_auth_no_authorization_ip_http200_404_and_429_body(
) -> Result<(), Box<dyn std::error::Error>> {
    run_async(async {
        let srv = MockKrwServer::start(vec![
            json_status(
                401,
                r#"{"error":{"name":"no_authorization_ip","message":"This IP is not allowed."}}"#,
            ),
            json_ok(r#"{"error":{"name":404,"message":"Code not found"}}"#),
            json_429(
                r#"{"error":{"name":"too_many_requests","message":"slow down ip","access_key":"synth-reflected"}}"#,
                "3.5",
            ),
        ])?;
        let clock = FixedClock(instant_at(BASE_UNIX_SECS)?);
        let scope = demo_scope(KrwVenue::Upbit);
        let client = UpbitReadClient::new(UpbitConfig::new(&srv.origin, test_creds()))?;

        let KrwObserved::Unknown { error: auth } = client
            .fetch_balances(&scope, &clock, deadline_5s()?)
            .await?
        else {
            return Err("expected auth error".into());
        };
        assert_eq!(auth.kind, KrwErrorKind::Authentication);
        assert_eq!(auth.code.as_deref(), Some("no_authorization_ip"));

        let KrwObserved::Unknown { error: sym } = client
            .fetch_ticker(&scope, "NOPE/KRW", &clock, deadline_5s()?)
            .await?
        else {
            return Err("expected symbol not found".into());
        };
        assert_eq!(sym.kind, KrwErrorKind::SymbolNotFound);

        let KrwObserved::Unknown { error: rl } = client
            .fetch_ticker(&scope, "BTC/KRW", &clock, deadline_5s()?)
            .await?
        else {
            return Err("expected 429".into());
        };
        assert_eq!(rl.kind, KrwErrorKind::RateLimited);
        assert_eq!(rl.status, Some(429));
        assert_eq!(rl.code.as_deref(), Some("too_many_requests"));
        assert!(rl.raw_body.is_none());
        assert!(!format!("{rl:?}").contains("slow down ip"));
        assert!(!format!("{rl:?}").contains("synth-reflected"));
        assert_eq!(rl.retry_after_secs, Some(dec("3.5")?));
        assert_eq!(srv.finish()?.len(), 3);
        Ok(())
    })
}

#[test]
fn upbit_fetch_order_preflight_and_identifier_query_hash() -> Result<(), Box<dyn std::error::Error>>
{
    run_async(async {
        let srv = MockKrwServer::start(vec![json_ok(
            r#"{"uuid":"u-99","identifier":"cid.ok_1","market":"KRW-BTC","side":"bid","ord_type":"limit","price":"50000000","volume":"0.01","executed_volume":"0","remaining_volume":"0.01","state":"wait","created_at":"2026-08-30T09:00:00+09:00"}"#,
        )])?;
        let clock = FixedClock(instant_at(BASE_UNIX_SECS)?);
        let scope = demo_scope(KrwVenue::Upbit);
        let client = UpbitReadClient::new(UpbitConfig::new(&srv.origin, test_creds()))?;

        for bad in [
            KrwOrderLookup::raw("BTC/KRW", None, None),
            KrwOrderLookup::raw("BTC/KRW", Some("u-1".to_owned()), Some("c-1".to_owned())),
            KrwOrderLookup::by_client_order_id("BTC/KRW", "bad/slash"),
            KrwOrderLookup::by_client_order_id("BTC/KRW", "x".repeat(65)),
        ] {
            let KrwObserved::Unknown { error } = client
                .fetch_order(&scope, &bad, &clock, deadline_5s()?)
                .await?
            else {
                return Err("expected invalid lookup".into());
            };
            assert_eq!(error.kind, KrwErrorKind::InvalidOrder);
        }
        let ok_lkp = KrwOrderLookup::by_client_order_id("BTC/KRW", "cid.ok_1");
        let KrwObserved::Known(ord) = client
            .fetch_order(&scope, &ok_lkp, &clock, deadline_5s()?)
            .await?
        else {
            return Err("expected order".into());
        };
        assert_eq!(ord.id, "u-99");
        assert_eq!(ord.client_order_id.as_deref(), Some("cid.ok_1"));
        let reqs = srv.finish()?;
        assert_eq!(reqs.len(), 1);
        let r0 = reqs.first().ok_or("missing req")?;
        assert_eq!(r0.raw_query, "identifier=cid.ok_1");
        let jwt = verify_bearer_jwt(r0, TEST_SECRET, "HS256")?;
        assert_eq!(
            jwt.get("query_hash").and_then(KrwJson::as_str),
            Some(sha512_hex("identifier=cid.ok_1").as_str())
        );
        Ok(())
    })
}

#[test]
fn independent_clients_never_reuse_nonce_and_zero_limit_matches_python(
) -> Result<(), Box<dyn std::error::Error>> {
    run_async(async {
        let srv = MockKrwServer::start(vec![json_ok("[]"), json_ok("[]")])?;
        let clock = FixedClock(instant_at(BASE_UNIX_SECS)?);
        let scope = demo_scope(KrwVenue::Upbit);
        for _ in 0..2 {
            let reader = UpbitReadClient::new(UpbitConfig::new(&srv.origin, test_creds()))?;
            let result = reader
                .fetch_my_trades(
                    &scope,
                    Some("XRP/KRW"),
                    None,
                    Some(0),
                    &clock,
                    deadline_5s()?,
                )
                .await?;
            assert!(matches!(result, KrwObserved::Known(_)));
        }
        let captures = srv.finish()?;
        let mut nonces = std::collections::BTreeSet::new();
        for request in captures {
            assert_eq!(request.raw_query, "state=done&limit=100&market=KRW-XRP");
            let jwt = verify_bearer_jwt(&request, TEST_SECRET, "HS256")?;
            assert!(nonces.insert(
                jwt.get("nonce")
                    .and_then(KrwJson::as_str)
                    .ok_or("no nonce")?
                    .to_owned()
            ));
        }
        assert_eq!(nonces.len(), 2);
        Ok(())
    })
}

#[test]
fn malformed_quantity_or_foreign_order_never_confirms_a_cancel(
) -> Result<(), Box<dyn std::error::Error>> {
    run_async(async {
        let cases = [
            ("u", "KRW-BTC", "bad"),
            ("u", "KRW-BTC", "0.40000000000000000000000000001"),
            ("u", "KRW-XRP", "0"),
            ("other", "KRW-BTC", "0"),
        ];
        let srv = MockKrwServer::start(cases.iter().map(|(id,market,qty)| json_ok(format!(
            r#"{{"uuid":"{id}","market":"{market}","state":"cancel","volume":"1","executed_volume":"{qty}"}}"#
        ))).collect())?;
        let clock = FixedClock(instant_at(BASE_UNIX_SECS)?);
        let scope = demo_scope(KrwVenue::Upbit);
        let client = UpbitReadClient::new(UpbitConfig::new(&srv.origin, test_creds()))?;
        for _ in cases {
            let lookup = KrwOrderLookup::by_order_id("BTC/KRW", "u");
            assert!(matches!(
                client
                    .fetch_order(&scope, &lookup, &clock, deadline_5s()?)
                    .await?,
                KrwObserved::Unknown { .. }
            ));
        }
        assert_eq!(srv.finish()?.len(), cases.len());
        Ok(())
    })
}
