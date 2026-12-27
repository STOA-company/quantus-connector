use qb_types::{Currency, Observed, Price};
use quantus_connector::{
    kis_order_fingerprint, KisAckStatus, KisOrderClient, KisOrderType, KisWriteError,
    KisWriteOutcome, LedgerState, Market, Mode, OrderSide,
};
use serde_json::Value;

use crate::{
    ledger::{kis_intent, kis_policy, make_guard, order_approval, InMemoryKisLedger},
    order_tests::make_order,
    server::{
        deadline, fixed_clock, http_json_reply, kis_config, runtime, scope, KisOrderAckEnvelope,
        OrderLoopbackServer, TestResult,
    },
};

fn assert_qty_notional_boundary(
    order_type: KisOrderType,
    expected_dvsn: &str,
    ack_id: &str,
) -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let server = OrderLoopbackServer::start(vec![http_json_reply(
        200,
        "OK",
        &KisOrderAckEnvelope::accepted(ack_id),
        "",
    )?])?;
    let client = KisOrderClient::new(kis_config(&server.origin, None))?;
    let ledger = InMemoryKisLedger::new();
    let sc = scope(Market::Kr, Mode::Paper);
    let policy = kis_policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let ref_70k = Price::parse("70000", Currency::new("KRW")?)?;

    // 10 shares x 70,000 KRW = 700,000 KRW > 500,000 KRW -> PolicyRejected, 0 HTTP.
    let over_order = make_order("005930", OrderSide::Buy, order_type, "10", None, None)?;
    let over_key = kis_intent("005930", OrderSide::Buy, 1);
    let over_app = order_approval(&sc, &over_key, &over_order, Some(&ref_70k), 1, now)?;
    let over_guard = make_guard(&policy, &over_app, &over_key, &sc, Some(&ref_70k));
    let over_res =
        rt.block_on(client.place_order(&over_guard, &over_order, &ledger, &clock, deadline()?));
    assert_eq!(
        over_res,
        Err(KisWriteError::PolicyRejected {
            reason: "policy_notional_limit_exceeded".to_owned(),
        })
    );
    assert!(ledger.snapshot(&over_key).is_none());

    // 2 shares x 70,000 KRW = 140,000 KRW <= 500,000 KRW -> POST 1 Accepted, ORD_UNPR = "0".
    let ok_order = make_order("005930", OrderSide::Buy, order_type, "2", None, None)?;
    let ok_key = kis_intent("005930", OrderSide::Buy, 2);
    let ok_app = order_approval(&sc, &ok_key, &ok_order, Some(&ref_70k), 1, now)?;
    let ok_guard = make_guard(&policy, &ok_app, &ok_key, &sc, Some(&ref_70k));
    let ok_res =
        rt.block_on(client.place_order(&ok_guard, &ok_order, &ledger, &clock, deadline()?))?;
    let KisWriteOutcome::Dispatched {
        outcome: Observed::Known(rec),
        record: Some(saved),
        ..
    } = ok_res
    else {
        return Err(format!("expected Dispatched Known order, got {ok_res:?}").into());
    };
    assert_eq!(rec.order_id, ack_id);
    assert_eq!(rec.status, KisAckStatus::Accepted);
    assert!(matches!(
        saved.state,
        LedgerState::Accepted { ref vendor_id, .. } if vendor_id == ack_id
    ));

    let captured = server.finish()?;
    assert_eq!(captured.len(), 1);
    let post = captured.first().ok_or("missing expected POST")?;
    assert_eq!(post.method, "POST");
    let body: Value = serde_json::from_slice(&post.body)?;
    assert_eq!(
        body.get("ORD_DVSN").and_then(Value::as_str),
        Some(expected_dvsn)
    );
    assert_eq!(body.get("ORD_QTY").and_then(Value::as_str), Some("2"));
    assert_eq!(body.get("ORD_UNPR").and_then(Value::as_str), Some("0"));
    Ok(())
}

#[test]
fn kr_market_order_notional_limit_enforces_qty_times_reference_price() -> TestResult {
    assert_qty_notional_boundary(KisOrderType::Market, "01", "9101")
}

#[test]
fn kr_after_hours_close_notional_limit_enforces_qty_times_reference_price() -> TestResult {
    assert_qty_notional_boundary(KisOrderType::AfterHoursClose, "06", "9102")
}

#[test]
fn kr_market_over_limit_only_emits_zero_http() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let server = OrderLoopbackServer::start(Vec::new())?;
    let client = KisOrderClient::new(kis_config(&server.origin, None))?;
    let ledger = InMemoryKisLedger::new();
    let sc = scope(Market::Kr, Mode::Paper);
    let policy = kis_policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let ref_70k = Price::parse("70000", Currency::new("KRW")?)?;

    for (leg, order_type) in [
        (1, KisOrderType::Market),
        (2, KisOrderType::AfterHoursClose),
    ] {
        let key = kis_intent("005930", OrderSide::Buy, leg);
        let order = make_order("005930", OrderSide::Buy, order_type, "10", None, None)?;
        let app = order_approval(&sc, &key, &order, Some(&ref_70k), 1, now)?;
        let guard = make_guard(&policy, &app, &key, &sc, Some(&ref_70k));
        let res = rt.block_on(client.place_order(&guard, &order, &ledger, &clock, deadline()?));
        assert_eq!(
            res,
            Err(KisWriteError::PolicyRejected {
                reason: "policy_notional_limit_exceeded".to_owned(),
            })
        );
    }

    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn market_reference_price_fingerprint_binds_normalized_amount_and_currency() -> TestResult {
    let sc = scope(Market::Kr, Mode::Paper);
    let key = kis_intent("005930", OrderSide::Buy, 1);
    let krw = Currency::new("KRW")?;
    let usd = Currency::new("USD")?;
    let ref_70k = Price::parse("70000", krw.clone())?;
    let ref_70k_dec = Price::parse("70000.00", krw.clone())?;
    let ref_1k = Price::parse("1000", krw)?;
    let ref_usd = Price::parse("70000", usd)?;

    let mkt_10 = make_order(
        "005930",
        OrderSide::Buy,
        KisOrderType::Market,
        "10",
        None,
        None,
    )?;
    let limit_2 = make_order(
        "005930",
        OrderSide::Buy,
        KisOrderType::Limit,
        "2",
        Some(("70000", "KRW")),
        None,
    )?;

    assert_eq!(
        kis_order_fingerprint(&sc, &key, &mkt_10, Some(&ref_70k))?,
        kis_order_fingerprint(&sc, &key, &mkt_10, Some(&ref_70k_dec))?
    );
    assert_ne!(
        kis_order_fingerprint(&sc, &key, &mkt_10, Some(&ref_70k))?,
        kis_order_fingerprint(&sc, &key, &mkt_10, Some(&ref_1k))?
    );
    assert_ne!(
        kis_order_fingerprint(&sc, &key, &mkt_10, Some(&ref_70k))?,
        kis_order_fingerprint(&sc, &key, &mkt_10, Some(&ref_usd))?
    );
    assert_eq!(
        kis_order_fingerprint(&sc, &key, &limit_2, Some(&ref_70k)),
        Err(KisWriteError::InvalidConfig {
            reason: "kis_limit_order_forbids_reference_price".to_owned(),
        })
    );
    assert_eq!(
        kis_order_fingerprint(&sc, &key, &mkt_10, None),
        Err(KisWriteError::PolicyRejected {
            reason: "kis_market_reference_price_required".to_owned(),
        })
    );
    Ok(())
}

#[test]
fn market_reference_price_rejections_and_bypass_emit_zero_http() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let server = OrderLoopbackServer::start(Vec::new())?;
    let client = KisOrderClient::new(kis_config(&server.origin, None))?;
    let ledger = InMemoryKisLedger::new();
    let sc = scope(Market::Kr, Mode::Paper);
    let policy = kis_policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let key = kis_intent("005930", OrderSide::Buy, 1);

    let krw = Currency::new("KRW")?;
    let usd = Currency::new("USD")?;
    let ref_70k = Price::parse("70000", krw.clone())?;
    let ref_1k = Price::parse("1000", krw.clone())?;
    let ref_zero = Price::parse("0", krw.clone())?;
    let ref_neg = Price::parse("-500", krw)?;
    let ref_usd = Price::parse("70000", usd)?;

    let mkt_10 = make_order(
        "005930",
        OrderSide::Buy,
        KisOrderType::Market,
        "10",
        None,
        None,
    )?;
    let mkt_app_70k = order_approval(&sc, &key, &mkt_10, Some(&ref_70k), 1, now)?;
    for (ref_arg, expected) in [
        (
            None,
            KisWriteError::PolicyRejected {
                reason: "kis_market_reference_price_required".to_owned(),
            },
        ),
        (
            Some(&ref_zero),
            KisWriteError::PolicyRejected {
                reason: "kis_non_positive_market_reference_price".to_owned(),
            },
        ),
        (
            Some(&ref_neg),
            KisWriteError::PolicyRejected {
                reason: "kis_non_positive_market_reference_price".to_owned(),
            },
        ),
        (
            Some(&ref_usd),
            KisWriteError::PolicyRejected {
                reason: "policy_notional_currency_mismatch".to_owned(),
            },
        ),
        // Bypass attempt: approval bound 70,000 KRW, call lowers ref price to 1,000 KRW.
        (
            Some(&ref_1k),
            KisWriteError::ApprovalRejected {
                reason: "approval_fingerprint_mismatch".to_owned(),
            },
        ),
    ] {
        let guard = make_guard(&policy, &mkt_app_70k, &key, &sc, ref_arg);
        let res = rt.block_on(client.place_order(&guard, &mkt_10, &ledger, &clock, deadline()?));
        assert_eq!(res, Err(expected));
    }

    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn close_bypass_limit_ref_and_overflow_reject_with_zero_http() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let server = OrderLoopbackServer::start(Vec::new())?;
    let client = KisOrderClient::new(kis_config(&server.origin, None))?;
    let ledger = InMemoryKisLedger::new();
    let sc = scope(Market::Kr, Mode::Paper);
    let policy = kis_policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let key = kis_intent("005930", OrderSide::Buy, 1);

    let krw = Currency::new("KRW")?;
    let ref_70k = Price::parse("70000", krw.clone())?;
    let ref_1k = Price::parse("1000", krw.clone())?;
    let close_10 = make_order(
        "005930",
        OrderSide::Buy,
        KisOrderType::AfterHoursClose,
        "10",
        None,
        None,
    )?;
    let limit_2 = make_order(
        "005930",
        OrderSide::Buy,
        KisOrderType::Limit,
        "2",
        Some(("70000", "KRW")),
        None,
    )?;

    // AfterHoursClose rejects missing reference price and lowered-price bypass.
    let close_app_70k = order_approval(&sc, &key, &close_10, Some(&ref_70k), 1, now)?;
    let close_missing = make_guard(&policy, &close_app_70k, &key, &sc, None);
    assert_eq!(
        rt.block_on(client.place_order(&close_missing, &close_10, &ledger, &clock, deadline()?)),
        Err(KisWriteError::PolicyRejected {
            reason: "kis_market_reference_price_required".to_owned(),
        })
    );
    let close_bypass = make_guard(&policy, &close_app_70k, &key, &sc, Some(&ref_1k));
    assert_eq!(
        rt.block_on(client.place_order(&close_bypass, &close_10, &ledger, &clock, deadline()?)),
        Err(KisWriteError::ApprovalRejected {
            reason: "approval_fingerprint_mismatch".to_owned(),
        })
    );

    // Limit order forbids attaching market_reference_price.
    let limit_app = order_approval(&sc, &key, &limit_2, None, 1, now)?;
    let limit_with_ref = make_guard(&policy, &limit_app, &key, &sc, Some(&ref_70k));
    assert_eq!(
        rt.block_on(client.place_order(&limit_with_ref, &limit_2, &ledger, &clock, deadline()?)),
        Err(KisWriteError::InvalidConfig {
            reason: "kis_limit_order_forbids_reference_price".to_owned(),
        })
    );

    // Exact decimal overflow on qty * ref_price fails closed with 0 HTTP.
    let max_qty_order = make_order(
        "005930",
        OrderSide::Buy,
        KisOrderType::Market,
        "18446744073709551615",
        None,
        None,
    )?;
    let huge_ref = Price::parse("79228162514264337593543950335", krw)?;
    let huge_app = order_approval(&sc, &key, &max_qty_order, Some(&huge_ref), 1, now)?;
    let huge_guard = make_guard(&policy, &huge_app, &key, &sc, Some(&huge_ref));
    assert_eq!(
        rt.block_on(client.place_order(&huge_guard, &max_qty_order, &ledger, &clock, deadline()?)),
        Err(KisWriteError::InvalidConfig {
            reason: "kis_order_notional_overflow".to_owned(),
        })
    );

    assert!(server.finish()?.is_empty());
    Ok(())
}
