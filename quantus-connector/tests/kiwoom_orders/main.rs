mod cancel_partial_tests;
mod cancel_tests;
mod ledger;
mod order_and_cancel_tests;
#[path = "../common/pg_faithful_ledger.rs"]
pub mod pg_faithful_ledger;
mod regular;
mod server;

use qb_types::{Currency, Price, Qty, Secret};
use quantus_connector::{
    KiwoomCancelOrderRequest, KiwoomConfig, KiwoomCredentials, KiwoomEnv, KiwoomNewOrderRequest,
    KiwoomOrderClient, KiwoomOrderDispatchOutcome, KiwoomOrderError, KiwoomOrderSubmitOutcome,
    KiwoomOrderType, KiwoomWriteProfile, Market, Mode, OrderSide, KIWOOM_PROD_BASE_URL,
};
use serde_json::{json, Value};

use crate::{
    ledger::{cancel_approval, guard, intent, order_approval, policy, InMemoryKiwoomLedger},
    server::{
        deadline, fixed_clock, json_reply, order_config, runtime, scope, OrderLoopbackServer,
        TestResult, TEST_APP_KEY, TEST_TOKEN, VALID_FUTURE_EXPIRES_DT,
    },
};

pub(crate) fn kr_buy_req() -> Result<KiwoomNewOrderRequest, Box<dyn std::error::Error>> {
    Ok(KiwoomNewOrderRequest {
        symbol: "005930".to_owned(),
        side: OrderSide::Buy,
        order_type: KiwoomOrderType::Limit,
        quantity: Qty::parse("1")?,
        price: Some(Price::parse("70000", Currency::new("KRW")?)?),
        us_venue: None,
    })
}

fn assert_legacy_profile_rejected(origin: &str) -> TestResult {
    let rt = runtime()?;
    let (clock, now) = fixed_clock()?;
    let sc = scope(Market::Kr, Mode::Paper);
    let pol = policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let req = kr_buy_req()?;
    let client = KiwoomOrderClient::new(order_config(
        origin,
        KiwoomWriteProfile::LegacyStandaloneReference,
        Some(VALID_FUTURE_EXPIRES_DT),
    ))?;
    assert_eq!(
        client.write_profile(),
        KiwoomWriteProfile::LegacyStandaloneReference
    );
    let ledger = InMemoryKiwoomLedger::new();
    let key = intent("005930", OrderSide::Buy, 1);
    let app = order_approval(&sc, &key, &req, 1, now)?;
    let expected = Some(KiwoomOrderError::PreSendRejected {
        reason: "kiwoom_legacy_profile_write_forbidden".to_owned(),
    });
    assert_eq!(
        rt.block_on(client.submit_order(
            &guard(&pol, &app, &key, &sc),
            &req,
            &ledger,
            &clock,
            deadline()?
        ))
        .err(),
        expected
    );
    let cncl = KiwoomCancelOrderRequest {
        order_id: "00024".to_owned(),
        symbol: "005930".to_owned(),
        quantity: Qty::parse("1")?,
        us_venue: None,
        original_intent_key: key,
    };
    let cncl_key = intent("005930", OrderSide::Buy, 2);
    let cncl_app = cancel_approval(&sc, &cncl_key, &cncl, 1, now)?;
    assert_eq!(
        rt.block_on(client.cancel_order(
            &guard(&pol, &cncl_app, &cncl_key, &sc),
            &cncl,
            &ledger,
            &clock,
            deadline()?
        ))
        .err(),
        expected
    );
    assert_eq!(ledger.claim_calls(), 0);
    Ok(())
}

#[test]
fn tr_conflict_profile_separation_canonical_sends_ordr_once_and_legacy_profile_blocked(
) -> TestResult {
    assert_eq!(
        KiwoomWriteProfile::CanonicalRest.kr_order_path(),
        "/api/dostk/ordr"
    );
    assert_eq!(KiwoomWriteProfile::CanonicalRest.kr_buy_tr_id(), "kt10000");
    assert_eq!(
        KiwoomWriteProfile::CanonicalRest.kr_sell_tr_id(),
        Some("kt10001")
    );
    assert_eq!(
        KiwoomWriteProfile::CanonicalRest.kr_cancel_tr_id(),
        Some("kt10003")
    );
    assert!(KiwoomWriteProfile::CanonicalRest.is_write_executable());
    assert_eq!(
        KiwoomWriteProfile::LegacyStandaloneReference.kr_order_path(),
        "/api/dostk/order"
    );
    assert_eq!(
        KiwoomWriteProfile::LegacyStandaloneReference.kr_buy_tr_id(),
        "kt00001"
    );
    assert!(!KiwoomWriteProfile::LegacyStandaloneReference.is_write_executable());

    let ack = json!({"ord_no": "00024", "return_code": 0, "return_msg": "ok"});
    let server = OrderLoopbackServer::start(vec![json_reply(200, &ack, "")?])?;
    assert_legacy_profile_rejected(&server.origin)?;

    let client = KiwoomOrderClient::new(order_config(
        &server.origin,
        KiwoomWriteProfile::CanonicalRest,
        Some(VALID_FUTURE_EXPIRES_DT),
    ))?;
    let rt = runtime()?;
    let (clock, now) = fixed_clock()?;
    let sc = scope(Market::Kr, Mode::Paper);
    let pol = policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let req = kr_buy_req()?;
    let key = intent("005930", OrderSide::Buy, 1);
    let app = order_approval(&sc, &key, &req, 1, now)?;
    let ledger = InMemoryKiwoomLedger::new();
    let out = rt.block_on(client.submit_order(
        &guard(&pol, &app, &key, &sc),
        &req,
        &ledger,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        out,
        KiwoomOrderSubmitOutcome::Dispatched {
            outcome: KiwoomOrderDispatchOutcome::Accepted(ref r),
            ..
        } if r.order_id == "00024"
    ));

    let seen = server.finish()?;
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen.iter().filter(|r| r.path == "/api/dostk/ordr").count(),
        1
    );
    assert_eq!(
        seen.iter().filter(|r| r.path == "/api/dostk/order").count(),
        0
    );
    let call = seen.first().ok_or("missing call")?;
    assert_eq!(
        (call.method.as_str(), call.header("api-id")),
        ("POST", Some("kt10000"))
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&call.body)?,
        json!({"dmst_stex_tp": "KRX", "stk_cd": "005930", "ord_qty": "1", "ord_uv": "70000", "trde_tp": "0"})
    );
    Ok(())
}

#[test]
fn prod_live_and_expiring_token_blocked_with_zero_http_and_zero_claims() -> TestResult {
    let creds = KiwoomCredentials::new(
        Secret::new(TEST_TOKEN.to_owned()),
        Secret::new(TEST_APP_KEY.to_owned()),
    );
    assert_eq!(
        KiwoomOrderClient::new(KiwoomConfig::new(
            KiwoomEnv::Prod,
            KIWOOM_PROD_BASE_URL,
            creds
        ))
        .err(),
        Some(KiwoomOrderError::PreSendRejected {
            reason: "kiwoom_live_mode_forbidden".to_owned()
        })
    );

    let server = OrderLoopbackServer::start(Vec::new())?;
    let rt = runtime()?;
    let (clock, now) = fixed_clock()?;
    let ledger = InMemoryKiwoomLedger::new();
    let req = kr_buy_req()?;
    let key = intent("005930", OrderSide::Buy, 1);

    let client = KiwoomOrderClient::new(order_config(
        &server.origin,
        KiwoomWriteProfile::CanonicalRest,
        Some(VALID_FUTURE_EXPIRES_DT),
    ))?;
    let live_sc = scope(Market::Kr, Mode::Live);
    let live_pol = policy(Market::Kr, Mode::Live, 1, "500000")?;
    let live_app = order_approval(&live_sc, &key, &req, 1, now)?;
    assert_eq!(
        rt.block_on(client.submit_order(
            &guard(&live_pol, &live_app, &key, &live_sc),
            &req,
            &ledger,
            &clock,
            deadline()?
        ))
        .err(),
        Some(KiwoomOrderError::PreSendRejected {
            reason: "kiwoom_live_mode_forbidden".to_owned()
        })
    );

    let expiring = KiwoomOrderClient::new(order_config(
        &server.origin,
        KiwoomWriteProfile::CanonicalRest,
        Some("20260927010400"),
    ))?;
    let paper_sc = scope(Market::Kr, Mode::Paper);
    let pol = policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let app = order_approval(&paper_sc, &key, &req, 1, now)?;
    assert_eq!(
        rt.block_on(expiring.submit_order(
            &guard(&pol, &app, &key, &paper_sc),
            &req,
            &ledger,
            &clock,
            deadline()?
        ))
        .err(),
        Some(KiwoomOrderError::PreSendRejected {
            reason: "kiwoom_token_expired_or_expiring".to_owned()
        })
    );
    assert_eq!(ledger.claim_calls(), 0);
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn market_close_notional_and_ledger_claim_errors_send_zero_http() -> TestResult {
    let server = OrderLoopbackServer::start(Vec::new())?;
    let client = KiwoomOrderClient::new(order_config(
        &server.origin,
        KiwoomWriteProfile::CanonicalRest,
        Some(VALID_FUTURE_EXPIRES_DT),
    ))?;
    let rt = runtime()?;
    let (clock, now) = fixed_clock()?;
    let ledger = InMemoryKiwoomLedger::new();
    let sc = scope(Market::Kr, Mode::Paper);
    let pol = policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let req = kr_buy_req()?;
    let key = intent("005930", OrderSide::Buy, 1);

    for bad_type in [KiwoomOrderType::Market, KiwoomOrderType::Close] {
        let mut bad_req = req.clone();
        bad_req.order_type = bad_type;
        let bad_app = order_approval(&sc, &key, &bad_req, 1, now)?;
        assert_eq!(
            rt.block_on(client.submit_order(
                &guard(&pol, &bad_app, &key, &sc),
                &bad_req,
                &ledger,
                &clock,
                deadline()?
            ))
            .err(),
            Some(KiwoomOrderError::PreSendRejected {
                reason: "kiwoom_limit_orders_only".to_owned()
            })
        );
    }

    let app = order_approval(&sc, &key, &req, 1, now)?;
    let small_pol = policy(Market::Kr, Mode::Paper, 1, "50000")?;
    assert_eq!(
        rt.block_on(client.submit_order(
            &guard(&small_pol, &app, &key, &sc),
            &req,
            &ledger,
            &clock,
            deadline()?
        ))
        .err(),
        Some(KiwoomOrderError::PolicyRejected {
            reason: "policy_notional_limit_exceeded".to_owned()
        })
    );
    assert_eq!(ledger.claim_calls(), 0);

    ledger.inject_next_claim_failure("db_down");
    assert_eq!(
        rt.block_on(client.submit_order(
            &guard(&pol, &app, &key, &sc),
            &req,
            &ledger,
            &clock,
            deadline()?
        ))
        .err(),
        Some(KiwoomOrderError::LedgerUnavailable {
            reason: "db_down".to_owned()
        })
    );
    assert!(server.finish()?.is_empty());
    Ok(())
}
