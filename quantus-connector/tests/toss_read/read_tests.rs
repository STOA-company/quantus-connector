use std::time::Duration;

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Observed, Secret,
};
use quantus_connector::{
    AssetClass, AvailableBalanceSemantics, Broker, BrokerConfig, Instrument, Market, Mode, Product,
    ReadOnly, Scope, TossConfig, TossCredentials, TossEnv, TossOrderStatus, Venue,
};
use rust_decimal::Decimal;
use time::OffsetDateTime;

use crate::server::{
    json_ok, json_status, MockReply, MockTossServer, FIXED_UNIX_SECS, TEST_ACCOUNT_SEQ, TEST_TOKEN,
};

pub type TestResult = Result<(), Box<dyn std::error::Error>>;

pub fn fixed_clock() -> Result<FixedClock, Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(FIXED_UNIX_SECS)?;
    Ok(FixedClock(UtcInstant::from_offset(dt)?))
}

pub fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub fn build_broker(
    origin: &str,
    allow_us_pilot: bool,
) -> Result<Broker<ReadOnly>, Box<dyn std::error::Error>> {
    let creds = TossCredentials::new(Secret::new(TEST_TOKEN.to_owned()));
    let cfg = TossConfig::new(TossEnv::Mock, origin, creds, TEST_ACCOUNT_SEQ)
        .with_allow_us_pilot(allow_us_pilot);
    Ok(Broker::read_only(BrokerConfig::new().with_toss(cfg))?)
}

pub fn scope(market: Market, mode: Mode) -> Scope {
    Scope {
        venue: Venue::Toss,
        account_ref: "acct-toss-read-01".to_owned(),
        market,
        product: Product::Spot,
        mode,
        request_id: "req-toss-read-01".to_owned(),
    }
}

pub fn instrument(
    market: Market,
    symbol: &str,
    ccy: &str,
) -> Result<Instrument, Box<dyn std::error::Error>> {
    Ok(Instrument {
        asset_class: AssetClass::Equity,
        product: Product::Spot,
        market,
        symbol: symbol.to_owned(),
        exchange: if market == Market::Us { "US" } else { "KRX" }.to_owned(),
        currency: Currency::new(ccy)?,
    })
}

#[test]
fn kr_and_us_pilot_quotes_enforce_symbol_and_usd_currency_on_both_endpoints() -> TestResult {
    let server = MockTossServer::start(vec![
        json_ok(r#"{"result":[{"symbol":"005930","lastPrice":"70000"}]}"#),
        json_ok(r#"{"result":{"bids":[{"price":"69900"}],"asks":[{"price":"70100"}]}}"#),
        json_ok(r#"{"result":[{"symbol":"F","currency":"USD","lastPrice":"13.06"}]}"#),
        json_ok(r#"{"result":{"currency":"USD","bids":[{"price":"13.05"}],"asks":[]}}"#),
        json_ok(r#"{"result":[{"symbol":"000660","lastPrice":"70000"}]}"#),
        json_ok(r#"{"result":{"bids":[],"asks":[]}}"#),
        json_ok(r#"{"result":[{"symbol":"F","currency":"USD","lastPrice":"13.06"}]}"#),
        json_ok(r#"{"result":{"currency":"KRW","bids":[{"price":"13.05"}],"asks":[]}}"#),
    ])?;
    let broker = build_broker(&server.origin, true)?;
    let clock = fixed_clock()?;
    let rt = runtime()?;

    let kr_quote = rt.block_on(broker.quote(
        &scope(Market::Kr, Mode::Demo),
        &instrument(Market::Kr, "005930", "KRW")?,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        kr_quote,
        Observed::Known(ref q) if q.provider == Venue::Toss && q.price.amount() == "70000" && q.price.currency().as_str() == "KRW"
    ));

    let us_quote = rt.block_on(broker.quote(
        &scope(Market::Us, Mode::Demo),
        &instrument(Market::Us, "F", "USD")?,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        us_quote,
        Observed::Known(ref q) if q.market == Market::Us && q.price.amount() == "13.06" && q.price.currency().as_str() == "USD"
    ));

    let mismatch = rt.block_on(broker.quote(
        &scope(Market::Kr, Mode::Demo),
        &instrument(Market::Kr, "005930", "KRW")?,
        &clock,
        deadline()?,
    ))?;
    assert!(
        matches!(mismatch, Observed::Unknown { ref reason } if reason == "toss_quote_symbol_mismatch")
    );

    let bad_book_ccy = rt.block_on(broker.quote(
        &scope(Market::Us, Mode::Demo),
        &instrument(Market::Us, "F", "USD")?,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        bad_book_ccy,
        Observed::Unknown { ref reason } if reason == "toss_us_orderbook_currency_mismatch"
    ));

    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 8);
    assert!(reqs
        .iter()
        .all(|r| r.method == "GET" && r.has_valid_toss_headers()));
    assert_eq!(
        reqs.first().map(|r| r.path.as_str()),
        Some("/api/v1/prices")
    );
    assert_eq!(
        reqs.get(1).map(|r| r.path.as_str()),
        Some("/api/v1/orderbook")
    );
    Ok(())
}

#[test]
fn balances_and_us_funding_snapshot_validate_currencies_null_us_value_and_fx() -> TestResult {
    let server = MockTossServer::start(vec![
        json_ok(r#"{"result":{"marketValue":{"amount":{"krw":"140000","usd":"0"}},"items":[]}}"#),
        json_ok(r#"{"result":{"currency":"KRW","cashBuyingPower":"100000"}}"#),
        json_ok(r#"{"result":{"marketValue":{"amount":{"krw":null,"usd":null}},"items":[]}}"#),
        json_ok(r#"{"result":{"currency":"USD","cashBuyingPower":"250.50"}}"#),
        json_ok(
            r#"{"result":{"marketValue":{"amount":{"krw":"0","usd":null}},"items":[{"symbol":"AAPL","marketCountry":"US"}]}}"#,
        ),
        json_ok(r#"{"result":{"currency":"USD","cashBuyingPower":"10"}}"#),
        json_ok(r#"{"result":{"currency":"USD","cashBuyingPower":"12.34"}}"#),
        json_ok(r#"{"result":{"currency":"KRW","cashBuyingPower":"30000"}}"#),
        json_ok(r#"{"result":{"baseCurrency":"USD","quoteCurrency":"KRW","rate":"1381.2"}}"#),
        json_ok(r#"{"result":{"currency":"USD","cashBuyingPower":"12.34"}}"#),
        json_ok(r#"{"result":{"currency":"KRW","cashBuyingPower":"30000"}}"#),
        json_ok(r#"{"result":{"baseCurrency":"USD","quoteCurrency":"KRW","rate":"0"}}"#),
    ])?;
    let broker = build_broker(&server.origin, true)?;
    let clock = fixed_clock()?;
    let rt = runtime()?;

    let kr_bal =
        rt.block_on(broker.balances(&scope(Market::Kr, Mode::Demo), &clock, deadline()?))?;
    assert!(matches!(
        kr_bal,
        Observed::Known(ref snap)
            if snap.available_semantics == AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed
            && snap.entries.len() == 1
            && snap.entries.first().is_some_and(|e| e.free.amount() == "100000" && e.locked.amount() == "140000")
    ));

    // US empty holdings with null USD marketValue maps to "0".
    let us_bal =
        rt.block_on(broker.balances(&scope(Market::Us, Mode::Demo), &clock, deadline()?))?;
    assert!(matches!(
        us_bal,
        Observed::Known(ref snap)
            if snap.entries.first().is_some_and(|e| e.free.amount() == "250.5" && e.locked.amount() == "0")
    ));

    // US non-empty holdings with null USD marketValue is rejected as Unknown.
    let us_null_err =
        rt.block_on(broker.balances(&scope(Market::Us, Mode::Demo), &clock, deadline()?))?;
    assert!(
        matches!(us_null_err, Observed::Unknown { ref reason } if reason == "toss_holdings_null_market_value")
    );

    let funding = rt.block_on(broker.toss_funding_snapshot(
        &scope(Market::Us, Mode::Demo),
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(
        funding,
        Observed::Known(ref f)
            if f.usd_buying_power.amount() == "12.34"
            && f.krw_buying_power.amount() == "30000"
            && f.usd_krw_rate == Decimal::from_str_exact("1381.2")?
    ));

    let zero_fx = rt.block_on(broker.toss_funding_snapshot(
        &scope(Market::Us, Mode::Demo),
        &clock,
        deadline()?,
    ))?;
    assert!(
        matches!(zero_fx, Observed::Unknown { ref reason } if reason == "toss_non_positive_usd_krw_rate")
    );

    assert_eq!(server.finish()?.len(), 12);
    Ok(())
}

#[test]
fn open_orders_maps_all_states_and_rejects_has_next_and_duplicate_keys() -> TestResult {
    let orders_ok = r#"{"result":{"hasNext":false,"orders":[
        {"orderId":"o1","symbol":"005930","quantity":"5","execution":{"filledQuantity":"0"},"status":"PENDING"},
        {"orderId":"o2","symbol":"005930","quantity":"5","execution":{"filledQuantity":"2"},"status":"PARTIAL_FILLED"},
        {"orderId":"o3","symbol":"005930","quantity":"5","execution":{"filledQuantity":"5"},"status":"FILLED"},
        {"orderId":"o4","symbol":"005930","quantity":"5","execution":{"filledQuantity":"0"},"status":"CANCELED"},
        {"orderId":"o5","symbol":"005930","quantity":"5","execution":{"filledQuantity":"0"},"status":"REJECTED"},
        {"orderId":"o6","symbol":"005930","quantity":"5","execution":{"filledQuantity":"0"},"status":"WEIRD"}
    ]}}"#;
    let has_next_true = r#"{"result":{"hasNext":true,"orders":[{"orderId":"o1","symbol":"005930","quantity":"5","execution":{"filledQuantity":"0"},"status":"OPEN"}]}}"#;
    let dup_json = r#"{"result":{"hasNext":false,"hasNext":false,"orders":[]}}"#;
    let server = MockTossServer::start(vec![
        json_ok(orders_ok),
        json_ok(has_next_true),
        json_ok(dup_json),
        json_status(503, r#"{"error":{"code":"down"}}"#),
        MockReply::DropTcp,
    ])?;
    let broker = build_broker(&server.origin, false)?;
    let clock = fixed_clock()?;
    let rt = runtime()?;
    let sc = scope(Market::Kr, Mode::Demo);

    let list = rt.block_on(broker.toss_open_orders(&sc, Some("005930"), &clock, deadline()?))?;
    let Observed::Known(rows) = list else {
        return Err("expected Known open orders".into());
    };
    let statuses: Vec<TossOrderStatus> = rows.iter().map(|r| r.status).collect();
    assert_eq!(
        statuses,
        vec![
            TossOrderStatus::Open,
            TossOrderStatus::Partial,
            TossOrderStatus::Filled,
            TossOrderStatus::Cancelled,
            TossOrderStatus::Rejected,
            TossOrderStatus::Unknown,
        ]
    );

    let paged = rt.block_on(broker.toss_open_orders(&sc, None, &clock, deadline()?))?;
    assert!(
        matches!(paged, Observed::Unknown { ref reason } if reason == "toss_orders_pagination_unverified")
    );
    let dup = rt.block_on(broker.toss_open_orders(&sc, None, &clock, deadline()?))?;
    assert!(matches!(dup, Observed::Unknown { ref reason } if reason == "toss_duplicate_json_key"));
    let err_503 = rt.block_on(broker.toss_open_orders(&sc, None, &clock, deadline()?))?;
    assert!(matches!(err_503, Observed::Unknown { .. }));
    let dropped = rt.block_on(broker.toss_open_orders(&sc, None, &clock, deadline()?))?;
    assert!(matches!(dropped, Observed::Unknown { .. }));

    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 5);
    assert_eq!(
        reqs.first().map(|r| r.raw_query.as_str()),
        Some("status=OPEN&symbol=005930")
    );
    Ok(())
}
