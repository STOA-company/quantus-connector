//! Meritz public API tests with synthetic credentials and loopback HTTP only.
#[path = "kr_brokers_hardening/configs.rs"]
pub mod configs;
#[path = "common/kb_http_fixture.rs"]
pub mod http;
#[path = "common/pg_faithful_ledger.rs"]
pub mod pg_faithful_ledger;
#[path = "kr_brokers_hardening/server.rs"]
pub mod server;

use configs::{
    approval, broker, clock, deadline, instant, intent, known, ledger, meritz, policy, runtime,
    scope, unknown, Kr, APP_KEY, APP_SECRET, NOW_SECS,
};
use http::{kb_http as reply, MockKbOrderServer as Server};
use qb_types::{time::FixedClock, Currency, Price, Qty, Secret};
use quantus_connector::{
    issue_meritz_token, meritz_order_fingerprint, Broker, BrokerConfig, Market, MeritzConfig,
    MeritzEnv, MeritzNewOrderRequest, MeritzOrderClient, MeritzOrderError,
    MeritzOrderLifecycleStatus, MeritzOrderType, MeritzTokenIssueRequest, MeritzWriteGuard,
    OrderSide, Venue, MERITZ_TOKEN_EXPIRY_MARGIN_SECS,
};
use serde_json::json;
use server::TestResult;

fn token_request(origin: &str) -> MeritzTokenIssueRequest {
    MeritzTokenIssueRequest::mock(
        origin,
        Secret::new(APP_KEY.to_owned()),
        Secret::new(APP_SECRET.to_owned()),
    )
}

#[test]
fn issued_token_is_reused_until_the_expiry_margin_without_implicit_refresh() -> TestResult {
    let deposit = reply(
        200,
        r#"{"rsp_cd":"0000","data":{"oder_able_cash_amt":"35","tfam":50}}"#,
    );
    let server = Server::start(vec![
        reply(
            200,
            r#"{"access_token":"demo-only","token_type":"Bearer","expires_in":"3600"}"#,
        ),
        deposit.clone(),
        deposit,
    ])?;
    let rt = runtime()?;
    let request = token_request(&server.origin);
    let token = known(rt.block_on(issue_meritz_token(&request, &clock()?, deadline()?))?)?;
    assert_eq!(token.expires_at_unix_secs, NOW_SECS + 3600);
    let cutoff = token.expires_at_unix_secs - MERITZ_TOKEN_EXPIRY_MARGIN_SECS;
    let credentials = token.into_credentials(request.app_key, "AABBCCDDEEFF");
    let kr = scope(Kr::Meritz, Market::Kr);
    let cfg = MeritzConfig::new(&server.origin, credentials).with_bound_account(&kr.account_ref);
    let client = Broker::read_only(BrokerConfig::new().with_meritz(cfg))?;
    for at in [NOW_SECS, cutoff - 1] {
        let snapshot =
            known(rt.block_on(client.balances(&kr, &FixedClock(instant(at)?), deadline()?))?)?;
        let [cash] = snapshot.entries.as_slice() else {
            return Err("expected one cash balance".into());
        };
        assert_eq!(cash.asset, Currency::new("KRW")?);
        assert_eq!(cash.free.amount(), "35");
        assert_eq!(cash.locked.amount(), "15");
    }
    let expired = rt.block_on(client.balances(&kr, &FixedClock(instant(cutoff)?), deadline()?))?;
    assert_eq!(unknown(expired)?, "meritz_token_expired_or_expiring");
    let seen = server.finish()?;
    let [issue, first, second] = seen.as_slice() else {
        return Err("expected one issue and two reads".into());
    };
    assert_eq!(issue.method, "POST");
    assert_eq!(issue.path, "/oauth2/token");
    assert_eq!(
        issue.header("content-type"),
        Some("application/x-www-form-urlencoded")
    );
    assert_eq!(String::from_utf8_lossy(&issue.raw_body),
        format!("grant_type=client_credentials&client_id={APP_KEY}&client_secret={APP_SECRET}&scope=login"));
    for read in [first, second] {
        assert_eq!(read.method, "GET");
        assert_eq!(read.path, "/accounts/v1/me/deposit");
        assert_eq!(read.header("authorization"), Some("Bearer demo-only"));
        assert_eq!(read.header("mac_address"), Some("AABBCCDDEEFF"));
    }
    Ok(())
}

#[test]
fn invalid_or_refused_token_responses_never_yield_credentials() -> TestResult {
    let server = Server::start(vec![
        reply(403, r#"{"rsp_cd":"EGW00103","rsp_msg":"private detail"}"#),
        reply(200, r#"{"access_token":"demo-only","expires_in":0}"#),
        reply(503, r#"{"access_token":"demo-only","expires_in":3600}"#),
    ])?;
    let rt = runtime()?;
    let request = token_request(&server.origin);
    for expected in [
        "meritz_credentials_rejected_EGW00103",
        "meritz_token_response_invalid_expires_in",
        "meritz_unexpected_http_status_503",
    ] {
        let result = rt.block_on(issue_meritz_token(&request, &clock()?, deadline()?))?;
        assert_eq!(unknown(result)?, expected);
    }
    assert_eq!(server.finish()?.len(), 3);
    Ok(())
}

#[test]
fn wrong_account_cannot_read_cash_positions_or_orders() -> TestResult {
    let server = Server::start(vec![])?;
    let client = broker(Kr::Meritz, &server.origin)?;
    let mut kr = scope(Kr::Meritz, Market::Kr);
    kr.account_ref = "another-demo-account".into();
    let rt = runtime()?;
    let now = clock()?;
    for reason in [
        unknown(rt.block_on(client.balances(&kr, &now, deadline()?))?)?,
        unknown(rt.block_on(client.meritz_positions(&kr, &now, deadline()?))?)?,
        unknown(rt.block_on(client.meritz_orders(&kr, None, &now, deadline()?))?)?,
    ] {
        assert_eq!(reason, "meritz_account_ref_mismatch");
    }
    assert_eq!(client.http_attempts(Venue::Meritz), Some(0));
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn holdings_follow_the_cursor_and_deduplicate_overlapping_pages() -> TestResult {
    let row = json!({
        "ovrs_stck_symb_iscd":"DEMO", "iscd":"DEMO.OQ", "rmnd_clcd":"1",
        "ovrs_stck_mrkt_tr_cls_code":"0537", "crcd":"USD", "rmnd_dqty":"2.5",
        "seln_able_dqty":"3", "avrg_unpr":"4", "psnt_prc":"5", "frcr_vltn_amt":"12.5"
    });
    let server = Server::start(vec![
        reply(
            200,
            json!({"rsp_cd":"5762","tr_cont":"1","tr_cont_key":"next","data":[row]}).to_string(),
        ),
        reply(
            200,
            json!({"rsp_cd":"5766","tr_cont":"0","data":[row]}).to_string(),
        ),
    ])?;
    let client = broker(Kr::Meritz, &server.origin)?;
    let us = scope(Kr::Meritz, Market::Us);
    let snapshot =
        known(runtime()?.block_on(client.meritz_positions(&us, &clock()?, deadline()?))?)?;
    assert_eq!(snapshot.pages_fetched, 2);
    let [position] = snapshot.positions.as_slice() else {
        return Err("expected one holding".into());
    };
    assert_eq!(position.symbol, "DEMO");
    assert_eq!(position.quantity.value(), "2.5");
    assert_eq!(position.sellable, position.quantity);
    assert_eq!(position.market_value.amount(), "12.5");
    let seen = server.finish()?;
    let [first, next] = seen.as_slice() else {
        return Err("expected two pages".into());
    };
    assert_eq!(first.path, "/accounts/v1/me/overseas/holdings");
    assert_eq!(
        next.path,
        format!("{}?tr_cont=1&tr_cont_key=next", first.path)
    );
    Ok(())
}

#[test]
fn partial_sell_and_explicit_empty_history_are_distinct_from_incomplete_history() -> TestResult {
    let page = json!({"rsp_cd":"5766","tr_cont":"0","data":[{
        "oder_no":"0007","orgl_oder_no":0,"rctf_cncl_cls_code":"1","iscd":"A000001",
        "deal_cls_code":"1","odqt":5,"total_cntg_qty":2,"ncnt_qty":3,
        "oder_pros_stat_cls_code":"2","oder_unpr":"50","cntg_unpr":"51","oder_cls_code":"01"
    }]});
    let server = Server::start(vec![
        reply(200, page.to_string()),
        reply(200, r#"{"rsp_cd":"5766","tr_cont":"0","data":[]}"#),
        reply(200, r#"{"rsp_cd":"5762","tr_cont":"1","data":[]}"#),
    ])?;
    let client = broker(Kr::Meritz, &server.origin)?;
    let kr = scope(Kr::Meritz, Market::Kr);
    let rt = runtime()?;
    let read = || -> TestResult<_> {
        Ok(rt.block_on(client.meritz_orders(&kr, Some("000001"), &clock()?, deadline()?))?)
    };
    let result = known(read()?)?;
    let [order] = result.orders.as_slice() else {
        return Err("expected one order".into());
    };
    assert_eq!(order.order_id, "7");
    assert_eq!(order.symbol, "000001");
    assert_eq!(order.side, Some(OrderSide::Sell));
    assert_eq!(order.status, MeritzOrderLifecycleStatus::Partial);
    assert_eq!(order.filled.value(), "2");
    assert_eq!(order.remaining, Some(Qty::parse("3")?));
    assert!(known(read()?)?.orders.is_empty());
    assert_eq!(unknown(read()?)?, "meritz_missing_tr_cont_key");
    let seen = server.finish()?;
    assert_eq!(seen.len(), 3);
    assert!(seen.iter().all(|r| r.method == "GET"
        && r.path.starts_with("/trading/v1/orders/history?")
        && r.path.contains("iscd=A000001")));
    Ok(())
}

#[test]
fn malformed_or_failed_deposits_never_become_zero_balances() -> TestResult {
    let server = Server::start(vec![
        reply(200, ""),
        reply(
            200,
            r#"{"rsp_cd":"0000","data":{"tfam":5,"tfam":0,"oder_able_cash_amt":0}}"#,
        ),
        reply(200, r#"{"rsp_cd":"0000","data":null}"#),
        reply(401, ""),
        reply(
            503,
            r#"{"rsp_cd":"0000","data":{"tfam":5,"oder_able_cash_amt":5}}"#,
        ),
    ])?;
    let client = broker(Kr::Meritz, &server.origin)?;
    let kr = scope(Kr::Meritz, Market::Kr);
    let rt = runtime()?;
    for expected in [
        "meritz_invalid_json",
        "meritz_duplicate_json_key",
        "meritz_kr_deposit_missing_data",
        "meritz_unexpected_http_status_401",
        "meritz_unexpected_http_status_503",
    ] {
        assert_eq!(
            unknown(rt.block_on(client.balances(&kr, &clock()?, deadline()?))?)?,
            expected
        );
    }
    assert_eq!(server.finish()?.len(), 5);
    Ok(())
}

#[test]
fn default_locks_stop_submission_before_ledger_claim_or_http() -> TestResult {
    let server = Server::start(vec![])?;
    let kr = scope(Kr::Meritz, Market::Kr);
    let key = intent("000001", OrderSide::Buy, 1);
    let order = MeritzNewOrderRequest {
        symbol: key.instrument_id.clone(),
        side: key.side,
        order_type: MeritzOrderType::Limit,
        quantity: Qty::parse("1")?,
        price: Some(Price::parse("50", Currency::new("KRW")?)?),
        us_venue: None,
    };
    let guard = MeritzWriteGuard {
        policy: &policy(&kr)?,
        approval: &approval(&key, meritz_order_fingerprint(&kr, &key, &order)?)?,
        intent_key: &key,
        scope: &kr,
    };
    let ledger = ledger()?;
    let rt = runtime()?;
    for (verified, expected) in [
        (false, "meritz_spec_unverified"),
        (true, "meritz_live_orders_disabled"),
    ] {
        let config = meritz(&server.origin);
        assert_eq!(config.env, MeritzEnv::Mock);
        assert!(!config.spec_verified && !config.allow_live_orders && config.dry_run);
        let client = MeritzOrderClient::new(config.with_spec_verified(verified))?;
        let result =
            rt.block_on(client.submit_order(&guard, &order, &ledger, &clock()?, deadline()?));
        assert!(
            matches!(result, Err(MeritzOrderError::PreSendRejected { reason }) if reason == expected)
        );
    }
    assert_eq!(ledger.claim_calls(), 0);
    assert!(server.finish()?.is_empty());
    Ok(())
}
