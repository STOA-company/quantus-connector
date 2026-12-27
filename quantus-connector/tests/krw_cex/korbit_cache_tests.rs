//! Offline loopback Korbit 1+N/1+k policy & 60-second TTL cache tests.
use qb_types::time::FixedClock;
use quantus_connector::{
    parse_wire_decimal, KorbitConfig, KorbitReadClient, KrwObserved, KrwVenue, TickLadderError,
};
use rust_decimal::Decimal;

use crate::{
    ledger::demo_scope,
    server::{
        deadline_5s, instant_at, json_ok, json_status, run_async, test_creds, MockKrwServer,
        StepClock, BASE_UNIX_SECS,
    },
};

const PAIRS_JSON: &str = r#"{"success":true,"data":[{"symbol":"xrp_krw","status":"launched","baseCurrency":"xrp","quoteCurrency":"krw","minOrderValue":"5000","maxOrderValue":"1000000000"},{"symbol":"eth_krw","status":"launched","baseCurrency":"eth","quoteCurrency":"krw","minOrderValue":"5000","maxOrderValue":"1000000000"},{"symbol":"kda_krw","status":"stopped","baseCurrency":"kda","quoteCurrency":"krw","minOrderValue":"5000"}]}"#;
const XRP_POLICY: &str = r#"{"success":true,"data":[{"symbol":"xrp_krw","tickSizePolicy":[{"priceGte":"0","tickSize":"0.0001"},{"priceGte":"100","tickSize":"0.1"},{"priceGte":"1000","tickSize":"1"}]}]}"#;
const ETH_POLICY: &str = r#"{"success":true,"data":[{"symbol":"eth_krw","tickSizePolicy":[{"priceGte":"0","tickSize":"1"},{"priceGte":"1000000","tickSize":"1000"}]}]}"#;

fn dec(s: &str) -> Result<Decimal, Box<dyn std::error::Error>> {
    parse_wire_decimal(s).ok_or_else(|| format!("bad decimal {s}").into())
}

#[test]
fn korbit_fetch_markets_60s_ttl_cache_and_failure_isolation(
) -> Result<(), Box<dyn std::error::Error>> {
    run_async(async {
        let srv = MockKrwServer::start(vec![
            json_ok(PAIRS_JSON),       // #0 t=0 catalogue
            json_ok(XRP_POLICY),       // #1 t=0 xrp_krw policy (expires t=60)
            json_ok(ETH_POLICY),       // #2 t=30 eth_krw policy (expires t=90)
            json_ok(PAIRS_JSON),       // #3 t=60 catalogue refresh (expires t=120)
            json_status(500, r#"{}"#), // #4 t=60 xrp_krw 500 -> RequestFailed (NOT cached!)
            json_ok(XRP_POLICY),       // #5 t=65 xrp_krw retry succeeds
            json_ok(ETH_POLICY),       // #6 t=90 eth_krw expires & refreshes (catalogue warm!)
        ])?;
        let clock = StepClock::new(BASE_UNIX_SECS);
        let scope = demo_scope(KrwVenue::Korbit);
        let client = KorbitReadClient::new(KorbitConfig::new(&srv.origin, test_creds()))?;
        let p500 = dec("500")?;

        let m1_obs = client
            .fetch_markets(&scope, Some(&["XRP/KRW"]), &clock, deadline_5s()?)
            .await?;
        let KrwObserved::Known(m1) = m1_obs else {
            return Err("expected xrp".into());
        };
        assert_eq!(m1.first().and_then(|m| m.tick_at(p500)), Some(dec("0.1")?));
        let rules = m1
            .first()
            .and_then(|m| m.public_rules.as_ref())
            .ok_or("missing pair rules")?;
        assert_eq!((rules.source, rules.verified_on), (None, None));
        assert_eq!(
            m1.first().and_then(|m| m.effective_limit_qty_step()),
            Some(dec("0.00000001")?)
        );

        clock.advance_secs(30);
        let xrp_t = client
            .tick_at(&scope, "XRP/KRW", dec("1000")?, &clock, deadline_5s()?)
            .await?;
        assert_eq!(xrp_t, Some(dec("1")?));
        let eth_t = client
            .tick_at(&scope, "ETH/KRW", dec("2000000")?, &clock, deadline_5s()?)
            .await?;
        assert_eq!(eth_t, Some(dec("1000")?));

        // t=59s: catalogue + both policies warm -> 0 HTTP calls
        clock.set_secs(BASE_UNIX_SECS + 59);
        let warm_obs = client
            .fetch_markets(&scope, None, &clock, deadline_5s()?)
            .await?;
        assert!(
            matches!(warm_obs, KrwObserved::Known(v) if v.get(2).map(|m| m.active) == Some(false))
        );

        verify_korbit_expiry_and_retry(&client, &scope, &clock, p500).await?;
        let reqs = srv.finish()?;
        assert_eq!(reqs.len(), 7);
        assert_eq!(
            reqs.get(5).map(|r| r.raw_query.as_str()),
            Some("symbol=xrp_krw")
        );
        assert_eq!(
            reqs.get(6).map(|r| r.raw_query.as_str()),
            Some("symbol=eth_krw")
        );
        Ok(())
    })
}

async fn verify_korbit_expiry_and_retry(
    client: &KorbitReadClient,
    scope: &quantus_connector::KrwScope,
    clock: &StepClock,
    p500: Decimal,
) -> Result<(), Box<dyn std::error::Error>> {
    // t=60s: catalogue + XRP expire (ETH fetched at t=30 stays warm until t=90)
    clock.set_secs(BASE_UNIX_SECS + 60);
    let obs = client
        .fetch_markets(scope, None, clock, deadline_5s()?)
        .await?;
    let KrwObserved::Known(refreshed) = obs else {
        return Err("expected refreshed".into());
    };
    let xrp_fail = refreshed.first().ok_or("missing xrp")?;
    let err = xrp_fail
        .public_rules
        .as_ref()
        .and_then(|r| r.price_tick_ladder_error);
    assert_eq!(err, Some(TickLadderError::RequestFailed));
    assert_eq!(xrp_fail.tick_at(p500), None);
    // t=65s: failed XRP policy was not poisoned -> retry succeeds
    clock.advance_secs(5);
    assert_eq!(
        client
            .tick_at(scope, "XRP/KRW", p500, clock, deadline_5s()?)
            .await?,
        Some(dec("0.1")?)
    );
    // t=90s: ETH independent 60s TTL expires -> fetches ETH policy only
    clock.set_secs(BASE_UNIX_SECS + 90);
    assert_eq!(
        client
            .tick_at(scope, "ETH/KRW", dec("2000000")?, clock, deadline_5s()?)
            .await?,
        Some(dec("1000")?)
    );
    Ok(())
}

#[test]
fn korbit_empty_catalogue_not_cached_and_malformed_policy_dropped(
) -> Result<(), Box<dyn std::error::Error>> {
    run_async(async {
        let srv = MockKrwServer::start(vec![
            json_ok(r#"{"success":true,"data":[]}"#),
            json_ok(PAIRS_JSON),
            json_ok(
                r#"{"success":true,"data":[{"symbol":"btc_krw","tickSizePolicy":[{"priceGte":"0","tickSize":"1"}]}]}"#,
            ),
        ])?;
        let clock = FixedClock(instant_at(BASE_UNIX_SECS)?);
        let scope = demo_scope(KrwVenue::Korbit);
        let client = KorbitReadClient::new(KorbitConfig::new(&srv.origin, test_creds()))?;

        let KrwObserved::Known(empty) = client
            .fetch_markets(&scope, None, &clock, deadline_5s()?)
            .await?
        else {
            return Err("expected empty".into());
        };
        assert!(empty.is_empty());
        let KrwObserved::Known(list) = client
            .fetch_markets(&scope, Some(&["XRP/KRW"]), &clock, deadline_5s()?)
            .await?
        else {
            return Err("expected xrp".into());
        };
        let xrp = list.first().ok_or("missing xrp")?;
        assert_eq!(
            xrp.public_rules
                .as_ref()
                .and_then(|r| r.price_tick_ladder_error),
            Some(TickLadderError::Malformed)
        );
        assert_eq!(xrp.tick_at(dec("500")?), None);
        assert_eq!(srv.finish()?.len(), 3);
        Ok(())
    })
}
