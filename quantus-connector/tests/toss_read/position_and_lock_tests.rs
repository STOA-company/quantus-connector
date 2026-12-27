use qb_types::{Observed, Secret};
use quantus_connector::{
    Broker, BrokerConfig, ConnectorError, Market, Mode, TossConfig, TossCredentials, TossEnv,
};
use rust_decimal::Decimal;

use crate::{
    read_tests::{build_broker, deadline, fixed_clock, instrument, runtime, scope, TestResult},
    server::{json_ok, MockTossServer, TEST_ACCOUNT_SEQ, TEST_TOKEN},
};

#[test]
fn default_us_pilot_lock_prod_env_live_mode_and_zero_account_seq_block_with_zero_http() -> TestResult
{
    let server = MockTossServer::start(vec![])?;
    let creds = || TossCredentials::new(Secret::new(TEST_TOKEN.to_owned()));

    assert!(matches!(
        Broker::read_only(BrokerConfig::new().with_toss(TossConfig::new(
            TossEnv::Prod,
            &server.origin,
            creds(),
            TEST_ACCOUNT_SEQ
        ))),
        Err(ConnectorError::InvalidConfig { ref reason }) if reason == "toss_live_mode_forbidden"
    ));
    assert!(matches!(
        Broker::read_only(BrokerConfig::new().with_toss(TossConfig::new(
            TossEnv::Mock,
            &server.origin,
            creds(),
            0
        ))),
        Err(ConnectorError::InvalidConfig { ref reason }) if reason == "toss_invalid_account_seq"
    ));

    // Default config has allow_us_pilot == false: every US read fails with HTTP 0.
    let broker = build_broker(&server.origin, false)?;
    let clock = fixed_clock()?;
    let rt = runtime()?;
    let us_scope = scope(Market::Us, Mode::Demo);
    let us_inst = instrument(Market::Us, "AAPL", "USD")?;

    assert!(matches!(
        rt.block_on(broker.quote(&us_scope, &us_inst, &clock, deadline()?)),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "toss_us_pilot_disabled"
    ));
    assert!(matches!(
        rt.block_on(broker.balances(&us_scope, &clock, deadline()?)),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "toss_us_pilot_disabled"
    ));
    assert!(matches!(
        rt.block_on(broker.toss_funding_snapshot(&us_scope, &clock, deadline()?)),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "toss_us_pilot_disabled"
    ));
    assert!(matches!(
        rt.block_on(broker.toss_positions(&us_scope, &clock, deadline()?)),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "toss_us_pilot_disabled"
    ));
    assert!(matches!(
        rt.block_on(broker.toss_sellable_quantity(&us_scope, "AAPL", &clock, deadline()?)),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "toss_us_pilot_disabled"
    ));
    assert!(matches!(
        rt.block_on(broker.toss_open_orders(&us_scope, None, &clock, deadline()?)),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "toss_us_pilot_disabled"
    ));
    // KR funding_snapshot is also refused (US pilot only).
    assert!(matches!(
        rt.block_on(broker.toss_funding_snapshot(&scope(Market::Kr, Mode::Demo), &clock, deadline()?)),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "toss_us_funding_requires_pilot"
    ));
    // Mode::Live on KR is refused with HTTP 0.
    assert!(matches!(
        rt.block_on(broker.balances(&scope(Market::Kr, Mode::Live), &clock, deadline()?)),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "toss_live_mode_forbidden"
    ));
    assert!(server.finish()?.is_empty());
    Ok(())
}

#[test]
fn positions_preserve_us_exact_decimals_dedup_verbatim_and_spread_distinct_rows() -> TestResult {
    let holdings_us = r#"{"result":{"marketValue":{"amount":{"krw":"0","usd":"580"}},"items":[
        {"symbol":"NKE","name":"Nike","marketCountry":"US","currency":"USD","quantity":"0.3","averagePurchasePrice":"100","lastPrice":"100","marketValue":{"amount":"30"}},
        {"symbol":"NKE","name":"Nike","marketCountry":"US","currency":"USD","quantity":"0.3","averagePurchasePrice":"100","lastPrice":"100","marketValue":{"amount":"30"}},
        {"symbol":"AAPL","name":"Apple","marketCountry":"US","currency":"USD","quantity":"2","averagePurchasePrice":"100","lastPrice":"100","marketValue":{"amount":"200"}},
        {"symbol":"AAPL","name":"Apple","marketCountry":"US","currency":"KRW","quantity":"2.5","averagePurchasePrice":"100","lastPrice":"100","marketValue":{"amount":"250"}}
    ]}}"#;
    let server = MockTossServer::start(vec![
        json_ok(holdings_us),
        json_ok(r#"{"result":{"sellableQuantity":"0.3"}}"#),
        json_ok(r#"{"result":{"sellableQuantity":"3.2"}}"#),
        json_ok(holdings_us),
    ])?;
    let broker = build_broker(&server.origin, true)?;
    let clock = fixed_clock()?;
    let rt = runtime()?;
    let sc = scope(Market::Us, Mode::Demo);

    let Observed::Known(positions) =
        rt.block_on(broker.toss_positions(&sc, &clock, deadline()?))?
    else {
        return Err("expected Known US positions".into());
    };
    assert_eq!(positions.len(), 3);
    let nke = positions.first().ok_or("missing NKE")?;
    assert_eq!(
        (nke.symbol.as_str(), nke.quantity, nke.sellable),
        ("NKE", 0, 0)
    );
    assert_eq!(nke.quantity_exact, Some(Decimal::from_str_exact("0.3")?));
    assert_eq!(nke.sellable_exact, Some(Decimal::from_str_exact("0.3")?));

    let aapl_usd = positions.get(1).ok_or("missing AAPL USD")?;
    let aapl_krw = positions.get(2).ok_or("missing AAPL KRW")?;
    assert_eq!(aapl_usd.sellable_exact, Some(Decimal::from_str_exact("2")?));
    assert_eq!(
        aapl_krw.sellable_exact,
        Some(Decimal::from_str_exact("1.2")?)
    );
    assert_eq!((aapl_krw.quantity, aapl_krw.sellable), (2, 1));

    // Unheld symbol returns 0 without calling /api/v1/sellable-quantity.
    let unheld = rt.block_on(broker.toss_sellable_quantity(&sc, "MSFT", &clock, deadline()?))?;
    assert_eq!(unheld, Observed::Known(Decimal::ZERO));

    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 4);
    let sellable_reqs: Vec<&str> = reqs
        .iter()
        .filter(|r| r.path == "/api/v1/sellable-quantity")
        .map(|r| r.raw_query.as_str())
        .collect();
    assert_eq!(sellable_reqs, vec!["symbol=NKE", "symbol=AAPL"]);
    Ok(())
}

#[test]
fn holdings_reject_cross_market_same_symbol_sellable_above_sum_and_kr_decimals() -> TestResult {
    let cross_market = r#"{"result":{"marketValue":{"amount":{"krw":"0","usd":"0"}},"items":[
        {"symbol":"AAPL","name":"A","marketCountry":"KR","currency":"KRW","quantity":"2","averagePurchasePrice":"100","lastPrice":"100","marketValue":{"amount":"200"}},
        {"symbol":"AAPL","name":"A","marketCountry":"US","currency":"USD","quantity":"2","averagePurchasePrice":"100","lastPrice":"100","marketValue":{"amount":"200"}}
    ]}}"#;
    let us_2_5 = r#"{"result":{"marketValue":{"amount":{"krw":"0","usd":"250"}},"items":[
        {"symbol":"AAPL","name":"A","marketCountry":"US","currency":"USD","quantity":"2.5","averagePurchasePrice":"100","lastPrice":"100","marketValue":{"amount":"250"}}
    ]}}"#;
    let kr_frac = r#"{"result":{"marketValue":{"amount":{"krw":"50","usd":"0"}},"items":[
        {"symbol":"005930","name":"S","marketCountry":"KR","currency":"KRW","quantity":"0.5","averagePurchasePrice":"100","lastPrice":"100","marketValue":{"amount":"50"}}
    ]}}"#;
    let kr_ok = r#"{"result":{"marketValue":{"amount":{"krw":"140000","usd":"0"}},"items":[
        {"symbol":"005930","name":"S","marketCountry":"KR","currency":"KRW","quantity":"2","averagePurchasePrice":"68000","lastPrice":"70000","marketValue":{"amount":"140000"}}
    ]}}"#;
    let server = MockTossServer::start(vec![
        json_ok(cross_market),
        json_ok(cross_market),
        json_ok(us_2_5),
        json_ok(r#"{"result":{"sellableQuantity":"2.6"}}"#),
        json_ok(kr_frac),
        json_ok(r#"{"result":{"sellableQuantity":"0"}}"#),
        json_ok(kr_ok),
        json_ok(r#"{"result":{"sellableQuantity":"1"}}"#),
    ])?;
    let broker = build_broker(&server.origin, true)?;
    let clock = fixed_clock()?;
    let rt = runtime()?;
    let us_sc = scope(Market::Us, Mode::Demo);
    let kr_sc = scope(Market::Kr, Mode::Demo);

    // Cross-market collision stops BEFORE /api/v1/sellable-quantity.
    assert!(matches!(
        rt.block_on(broker.toss_positions(&us_sc, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "toss_holdings_symbol_in_both_markets"
    ));
    assert!(matches!(
        rt.block_on(broker.toss_sellable_quantity(&us_sc, "AAPL", &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "toss_holdings_symbol_in_both_markets"
    ));
    // 2.5 holding vs 2.6 sellable (both floor to 2) must still be rejected as Unknown.
    assert!(matches!(
        rt.block_on(broker.toss_positions(&us_sc, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "toss_sellable_exceeds_holding"
    ));
    // KR fractional holding rejected.
    assert!(matches!(
        rt.block_on(broker.toss_positions(&kr_sc, &clock, deadline()?))?,
        Observed::Unknown { ref reason } if reason == "toss_kr_non_integer_holding_quantity"
    ));
    // KR whole holding succeeds with exact fields None.
    let Observed::Known(kr_rows) =
        rt.block_on(broker.toss_positions(&kr_sc, &clock, deadline()?))?
    else {
        return Err("expected Known KR positions".into());
    };
    let row = kr_rows.first().ok_or("missing KR row")?;
    assert_eq!(
        (
            row.quantity,
            row.sellable,
            row.quantity_exact,
            row.sellable_exact
        ),
        (2, 1, None, None)
    );

    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 8);
    // First 2 requests were both /api/v1/holdings (0 sellable calls on cross-market collision).
    assert_eq!(
        reqs.first().map(|r| r.path.as_str()),
        Some("/api/v1/holdings")
    );
    assert_eq!(
        reqs.get(1).map(|r| r.path.as_str()),
        Some("/api/v1/holdings")
    );
    Ok(())
}
