use qb_types::{Currency, Observed, Price, Qty};
use quantus_connector::{
    KisAckStatus, KisOrderClient, KisOrderRequest, KisOrderType, KisUsVenue, KisWriteError,
    KisWriteOutcome, LedgerState, Market, Mode, OrderSide,
};
use serde_json::Value;

use crate::{
    ledger::{kis_intent, kis_policy, make_guard, order_approval, InMemoryKisLedger},
    server::{
        deadline, fixed_clock, http_json_reply, kis_config, runtime, scope, KisOrderAckEnvelope,
        OrderLoopbackServer, TestResult,
    },
};

pub(crate) fn make_order(
    symbol: &str,
    side: OrderSide,
    order_type: KisOrderType,
    qty: &str,
    price: Option<(&str, &str)>,
    us_venue: Option<KisUsVenue>,
) -> Result<KisOrderRequest, Box<dyn std::error::Error>> {
    let parsed_price = match price {
        Some((amt, ccy)) => Some(Price::parse(amt, Currency::new(ccy)?)?),
        None => None,
    };
    Ok(KisOrderRequest {
        symbol: symbol.to_owned(),
        side,
        order_type,
        quantity: Qty::parse(qty)?,
        price: parsed_price,
        us_venue,
    })
}

fn check_rejected_order(
    rt: &tokio::runtime::Runtime,
    client: &KisOrderClient,
    market: Market,
    mode: Mode,
    order: &KisOrderRequest,
    clock: &qb_types::time::FixedClock,
    expected_reason: &str,
) -> TestResult {
    let sc = scope(market, mode);
    let key = kis_intent(&order.symbol, order.side, 1);
    let policy_mode = if mode == Mode::Live {
        Mode::Paper
    } else {
        mode
    };
    let policy = kis_policy(market, policy_mode, 1, "1000000")?;
    let ref_ccy = if market == Market::Kr { "KRW" } else { "USD" };
    let ref_price = Price::parse("70000", Currency::new(ref_ccy)?)?;
    let market_ref = order.price.is_none().then_some(&ref_price);
    let approval = order_approval(&sc, &key, order, market_ref, 1, clock.0)?;
    let guard = make_guard(&policy, &approval, &key, &sc, market_ref);
    let ledger = InMemoryKisLedger::new();
    let res = rt.block_on(client.place_order(&guard, order, &ledger, clock, deadline()?));
    assert_eq!(
        res,
        Err(KisWriteError::Unsupported {
            reason: expected_reason.to_owned(),
        })
    );
    Ok(())
}

#[test]
fn single_post_orders_reject_fractional_us_market_venue_and_live_with_zero_http() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let server = OrderLoopbackServer::start(Vec::new())?;
    let client = KisOrderClient::new(kis_config(&server.origin, Some(KisUsVenue::Nasdaq)))?;
    let kr_p = Some(("70000", "KRW"));
    let us_p = Some(("190.5", "USD"));
    let nas = Some(KisUsVenue::Nasdaq);
    let nyse = Some(KisUsVenue::Nyse);

    let reqs = [
        (
            Market::Kr,
            Mode::Paper,
            make_order(
                "005930",
                OrderSide::Buy,
                KisOrderType::Limit,
                "1.5",
                kr_p,
                None,
            )?,
            "kis_fractional_order_unsupported",
        ),
        (
            Market::Us,
            Mode::Paper,
            make_order(
                "AAPL",
                OrderSide::Buy,
                KisOrderType::Limit,
                "0.25",
                us_p,
                nas,
            )?,
            "kis_fractional_order_unsupported",
        ),
        (
            Market::Us,
            Mode::Paper,
            make_order("AAPL", OrderSide::Buy, KisOrderType::Market, "1", None, nas)?,
            "kis_us_market_order_unsupported",
        ),
        (
            Market::Us,
            Mode::Paper,
            make_order("AAPL", OrderSide::Buy, KisOrderType::Limit, "1", us_p, None)?,
            "kis_us_venue_required",
        ),
        (
            Market::Us,
            Mode::Paper,
            make_order("AAPL", OrderSide::Buy, KisOrderType::Limit, "1", us_p, nyse)?,
            "kis_us_venue_mismatch",
        ),
        (
            Market::Kr,
            Mode::Live,
            make_order(
                "005930",
                OrderSide::Buy,
                KisOrderType::Limit,
                "1",
                kr_p,
                None,
            )?,
            "kis_live_mode_forbidden",
        ),
        (
            Market::Us,
            Mode::Live,
            make_order("AAPL", OrderSide::Buy, KisOrderType::Limit, "1", us_p, nas)?,
            "kis_live_mode_forbidden",
        ),
    ];
    for (market, mode, order, reason) in &reqs {
        check_rejected_order(&rt, &client, *market, *mode, order, &clock, reason)?;
    }
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn single_post_kr_limit_market_close_wire_contract() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let server = OrderLoopbackServer::start(vec![
        http_json_reply(200, "OK", &KisOrderAckEnvelope::accepted("8801"), "")?,
        http_json_reply(200, "OK", &KisOrderAckEnvelope::accepted("8802"), "")?,
        http_json_reply(200, "OK", &KisOrderAckEnvelope::accepted("8803"), "")?,
    ])?;
    let client = KisOrderClient::new(kis_config(&server.origin, None))?;
    let ledger = InMemoryKisLedger::new();
    let sc = scope(Market::Kr, Mode::Paper);
    let policy = kis_policy(Market::Kr, Mode::Paper, 1, "500000")?;
    let kr_ref = Price::parse("70000", Currency::new("KRW")?)?;
    let orders = kr_wire_cases(&kr_ref)?;

    for (leg_seq, order, ref_price, exp_id, _, _, _) in &orders {
        let key = kis_intent(&order.symbol, order.side, *leg_seq);
        let approval = order_approval(&sc, &key, order, *ref_price, 1, now)?;
        let guard = make_guard(&policy, &approval, &key, &sc, *ref_price);
        let outcome =
            rt.block_on(client.place_order(&guard, order, &ledger, &clock, deadline()?))?;
        let KisWriteOutcome::Dispatched {
            outcome: Observed::Known(rec),
            record: Some(saved),
            ..
        } = outcome
        else {
            return Err(format!("expected Dispatched Known KR order, got {outcome:?}").into());
        };
        assert_eq!(rec.order_id, *exp_id);
        assert_eq!(rec.status, KisAckStatus::Accepted);
        assert!(matches!(
            saved.state,
            LedgerState::Accepted { ref vendor_id, .. } if vendor_id == exp_id
        ));
    }

    let captured = server.finish()?;
    assert_eq!(captured.len(), 3);
    for (req, (_, _, _, _, tr_id, dvsn, unpr)) in captured.iter().zip(&orders) {
        assert_eq!(req.method, "POST");
        assert_eq!(req.target, "/uapi/domestic-stock/v1/trading/order-cash");
        assert_eq!(req.header("tr_id"), Some(*tr_id));
        let body: Value = serde_json::from_slice(&req.body)?;
        assert_eq!(body.get("ORD_DVSN").and_then(Value::as_str), Some(*dvsn));
        assert_eq!(body.get("ORD_UNPR").and_then(Value::as_str), Some(*unpr));
    }
    Ok(())
}

type KrWireCase<'a> = (
    u32,
    KisOrderRequest,
    Option<&'a Price>,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);

fn kr_wire_cases(kr_ref: &Price) -> Result<Vec<KrWireCase<'_>>, Box<dyn std::error::Error>> {
    Ok(vec![
        (
            1,
            make_order(
                "005930",
                OrderSide::Buy,
                KisOrderType::Limit,
                "2",
                Some(("70000", "KRW")),
                None,
            )?,
            None,
            "8801",
            "VTTC0802U",
            "00",
            "70000",
        ),
        (
            2,
            make_order(
                "005930",
                OrderSide::Sell,
                KisOrderType::Market,
                "1",
                None,
                None,
            )?,
            Some(kr_ref),
            "8802",
            "VTTC0801U",
            "01",
            "0",
        ),
        (
            3,
            make_order(
                "005930",
                OrderSide::Buy,
                KisOrderType::AfterHoursClose,
                "3",
                None,
                None,
            )?,
            Some(kr_ref),
            "8803",
            "VTTC0802U",
            "06",
            "0",
        ),
    ])
}

#[test]
fn single_post_us_limit_buy_and_sell_wire_contract() -> TestResult {
    let (clock, now) = fixed_clock()?;
    let rt = runtime()?;
    let server = OrderLoopbackServer::start(vec![
        http_json_reply(200, "OK", &KisOrderAckEnvelope::accepted("8901"), "")?,
        http_json_reply(200, "OK", &KisOrderAckEnvelope::accepted("8902"), "")?,
    ])?;
    let client = KisOrderClient::new(kis_config(&server.origin, Some(KisUsVenue::Nasdaq)))?;
    let ledger = InMemoryKisLedger::new();
    let buy = make_order(
        "AAPL",
        OrderSide::Buy,
        KisOrderType::Limit,
        "1",
        Some(("190.5", "USD")),
        Some(KisUsVenue::Nasdaq),
    )?;
    let sell = make_order(
        "AAPL",
        OrderSide::Sell,
        KisOrderType::Limit,
        "2",
        Some(("191.25", "USD")),
        Some(KisUsVenue::Nasdaq),
    )?;

    let sc_buy = scope(Market::Us, Mode::Paper);
    let key_buy = kis_intent("AAPL", OrderSide::Buy, 1);
    let pol_buy = kis_policy(Market::Us, Mode::Paper, 1, "1000")?;
    let app_buy = order_approval(&sc_buy, &key_buy, &buy, None, 1, now)?;
    let g_buy = make_guard(&pol_buy, &app_buy, &key_buy, &sc_buy, None);
    let r1 = rt.block_on(client.place_order(&g_buy, &buy, &ledger, &clock, deadline()?))?;

    let sc_sell = scope(Market::Us, Mode::Demo);
    let key_sell = kis_intent("AAPL", OrderSide::Sell, 2);
    let pol_sell = kis_policy(Market::Us, Mode::Demo, 1, "1000")?;
    let app_sell = order_approval(&sc_sell, &key_sell, &sell, None, 1, now)?;
    let g_sell = make_guard(&pol_sell, &app_sell, &key_sell, &sc_sell, None);
    let r2 = rt.block_on(client.place_order(&g_sell, &sell, &ledger, &clock, deadline()?))?;

    let (
        KisWriteOutcome::Dispatched {
            outcome: Observed::Known(rec1),
            ..
        },
        KisWriteOutcome::Dispatched {
            outcome: Observed::Known(rec2),
            ..
        },
    ) = (r1, r2)
    else {
        return Err("expected Dispatched Known US orders".into());
    };
    assert_eq!(
        (rec1.order_id.as_str(), rec1.status),
        ("8901", KisAckStatus::Accepted)
    );
    assert_eq!(
        (rec2.order_id.as_str(), rec2.status),
        ("8902", KisAckStatus::Accepted)
    );

    let captured = server.finish()?;
    assert_eq!(captured.len(), 2);
    let c1 = captured.first().ok_or("missing US buy")?;
    let c2 = captured.get(1).ok_or("missing US sell")?;
    assert_eq!(
        (c1.target.as_str(), c1.header("tr_id")),
        ("/uapi/overseas-stock/v1/trading/order", Some("VTTT1002U"))
    );
    assert_eq!(
        (c2.target.as_str(), c2.header("tr_id")),
        ("/uapi/overseas-stock/v1/trading/order", Some("VTTT1006U"))
    );
    let b1: Value = serde_json::from_slice(&c1.body)?;
    assert_eq!(b1.get("OVRS_EXCG_CD").and_then(Value::as_str), Some("NASD"));
    assert_eq!(
        b1.get("OVRS_ORD_UNPR").and_then(Value::as_str),
        Some("190.5")
    );
    Ok(())
}
