use std::time::Duration;

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Money, Observed, Price, Secret,
};
use quantus_connector::{
    AssetClass, AvailableBalanceSemantics, Broker, BrokerConfig, BybitConfig, BybitCredentials,
    BybitMarginMode, BybitOrderClient, ConnectorError, Instrument, Market, Mode, Product, ReadOnly,
    Scope, Venue,
};
use time::OffsetDateTime;

use crate::server::{
    json_ok, MockBybitServer, FIXED_UNIX_MS, FIXED_UNIX_SECS, TEST_KEY, TEST_REFERER, TEST_SECRET,
};

pub type TestResult = Result<(), Box<dyn std::error::Error>>;

pub fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub fn fixed_clock() -> Result<FixedClock, Box<dyn std::error::Error>> {
    let dt = OffsetDateTime::from_unix_timestamp(FIXED_UNIX_SECS)?;
    Ok(FixedClock(UtcInstant::from_offset(dt)?))
}

pub fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub fn bybit_scope(product: Product, mode: Mode) -> Scope {
    Scope {
        venue: Venue::Bybit,
        account_ref: "acct-bybit-01".to_owned(),
        market: Market::Crypto,
        product,
        mode,
        request_id: "req-read-01".to_owned(),
    }
}

pub fn build_broker(origin: &str) -> Result<Broker<ReadOnly>, ConnectorError> {
    let creds = BybitCredentials::new(
        Secret::new(TEST_KEY.to_owned()),
        Secret::new(TEST_SECRET.to_owned()),
    );
    let cfg = BybitConfig::new(origin, creds).with_referer(TEST_REFERER);
    Broker::read_only(BrokerConfig::new().with_bybit(cfg))
}

#[test]
fn quote_spot_and_linear_use_exact_decimal_and_ms_timestamp() -> TestResult {
    let server = MockBybitServer::start(vec![
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"category":"spot","list":[{"symbol":"BTCUSDT","lastPrice":"65432.125"}]},"time":1700000000123}"#,
        ),
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"category":"linear","list":[{"symbol":"BTCUSDT","lastPrice":"65430.5"}]},"time":1700000000456}"#,
        ),
    ])?;
    let broker = build_broker(&server.origin)?;
    let rt = runtime()?;
    let clock = fixed_clock()?;

    let spot_inst = Instrument {
        asset_class: AssetClass::Crypto,
        product: Product::Spot,
        market: Market::Crypto,
        symbol: "BTC/USDT".to_owned(),
        exchange: "BYBIT".to_owned(),
        currency: Currency::new("USDT")?,
    };
    let spot_quote = rt.block_on(broker.quote(
        &bybit_scope(Product::Spot, Mode::Demo),
        &spot_inst,
        &clock,
        deadline()?,
    ))?;
    match spot_quote {
        Observed::Known(q) => {
            assert_eq!(q.provider, Venue::Bybit);
            assert_eq!(q.symbol, "BTC/USDT");
            assert_eq!(q.price, Price::parse("65432.125", Currency::new("USDT")?)?);
            assert_eq!(
                q.observed_at.utc().unix_timestamp_nanos(),
                1_700_000_000_123_000_000
            );
        }
        Observed::Unknown { reason } => return Err(format!("unexpected unknown: {reason}").into()),
    }

    let linear_inst = Instrument {
        asset_class: AssetClass::Crypto,
        product: Product::Linear,
        market: Market::Crypto,
        symbol: "BTC/USDT:USDT".to_owned(),
        exchange: "BYBIT".to_owned(),
        currency: Currency::new("USDT")?,
    };
    let linear_quote = rt.block_on(broker.quote(
        &bybit_scope(Product::Linear, Mode::Paper),
        &linear_inst,
        &clock,
        deadline()?,
    ))?;
    assert!(matches!(linear_quote, Observed::Known(ref q) if q.symbol == "BTC/USDT:USDT"));

    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs.first().map(|r| r.path.as_str()),
        Some("/v5/market/tickers")
    );
    assert_eq!(
        reqs.first().map(|r| r.raw_query.as_str()),
        Some("category=spot&symbol=BTCUSDT")
    );
    assert_eq!(
        reqs.first().and_then(|r| r.header("referer")),
        Some(TEST_REFERER)
    );
    assert_eq!(
        reqs.get(1).map(|r| r.raw_query.as_str()),
        Some("category=linear&symbol=BTCUSDT")
    );
    Ok(())
}

#[test]
fn quote_rejects_inverse_live_missing_time_and_empty_list() -> TestResult {
    let server = MockBybitServer::start(vec![
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"symbol":"BTCUSDT","lastPrice":"65000"}]},"time":0}"#,
        ),
        json_ok(r#"{"retCode":0,"retMsg":"OK","result":{"list":[]},"time":1700000000000}"#),
        json_ok(
            r#"{"retCode":0,"retCode":0,"result":{"list":[{"symbol":"BTCUSDT","lastPrice":"65000"}]},"time":1700000000000}"#,
        ),
    ])?;
    let broker = build_broker(&server.origin)?;
    let rt = runtime()?;
    let clock = fixed_clock()?;

    let inverse_inst = Instrument {
        asset_class: AssetClass::Crypto,
        product: Product::Linear,
        market: Market::Crypto,
        symbol: "BTC/USD:BTC".to_owned(),
        exchange: "BYBIT".to_owned(),
        currency: Currency::new("USD")?,
    };
    assert!(matches!(
        rt.block_on(broker.quote(
            &bybit_scope(Product::Linear, Mode::Demo),
            &inverse_inst,
            &clock,
            deadline()?,
        )),
        Err(ConnectorError::Unsupported { .. })
    ));

    let spot_inst = Instrument {
        asset_class: AssetClass::Crypto,
        product: Product::Spot,
        market: Market::Crypto,
        symbol: "BTC/USDT".to_owned(),
        exchange: "BYBIT".to_owned(),
        currency: Currency::new("USDT")?,
    };
    assert!(matches!(
        rt.block_on(broker.quote(
            &bybit_scope(Product::Spot, Mode::Live),
            &spot_inst,
            &clock,
            deadline()?,
        )),
        Err(ConnectorError::Unsupported { ref reason }) if reason == "bybit_live_mode_forbidden"
    ));

    for _ in 0..3 {
        let obs = rt.block_on(broker.quote(
            &bybit_scope(Product::Spot, Mode::Demo),
            &spot_inst,
            &clock,
            deadline()?,
        ))?;
        assert!(matches!(obs, Observed::Unknown { .. }));
    }
    assert_eq!(server.finish()?.len(), 3);
    Ok(())
}

#[test]
fn balances_uta_empty_available_falls_back_to_wallet_minus_locked_and_unknown_on_both_missing(
) -> TestResult {
    let server = MockBybitServer::start(vec![
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"coin":[{"coin":"USDT","walletBalance":"100.12345678","locked":"12.00000001","availableToWithdraw":""},{"coin":"BTC","walletBalance":"0.5","locked":"0.1","availableToWithdraw":"0.4"}]}]}}"#,
        ),
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"list":[{"coin":[{"coin":"USDT","walletBalance":"","locked":"0","availableToWithdraw":""}]}]}}"#,
        ),
    ])?;
    let broker = build_broker(&server.origin)?;
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let scope = bybit_scope(Product::Spot, Mode::Demo);

    let first = rt.block_on(broker.balances(&scope, &clock, deadline()?))?;
    match first {
        Observed::Known(bal) => {
            assert_eq!(
                bal.available_semantics,
                AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed
            );
            assert_eq!(bal.entries.len(), 2);
            let usdt = bal.entries.first().ok_or("missing usdt")?;
            assert_eq!(usdt.asset, Currency::new("USDT")?);
            assert_eq!(
                usdt.free,
                Money::parse("88.12345677", Currency::new("USDT")?)?
            );
            assert_eq!(
                usdt.locked,
                Money::parse("12.00000001", Currency::new("USDT")?)?
            );
        }
        Observed::Unknown { reason } => return Err(format!("unexpected unknown: {reason}").into()),
    }

    assert!(matches!(
        rt.block_on(broker.balances(&scope, &clock, deadline()?))?,
        Observed::Unknown { .. }
    ));

    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 2);
    for req in &reqs {
        assert_eq!(req.path, "/v5/account/wallet-balance");
        assert_eq!(req.raw_query, "accountType=UNIFIED");
        assert!(req.sig_valid);
        assert_eq!(
            req.header("x-bapi-timestamp"),
            Some(FIXED_UNIX_MS.to_string().as_str())
        );
        assert_eq!(req.header("x-bapi-recv-window"), Some("5000"));
        assert_eq!(req.header("referer"), Some(TEST_REFERER));
    }
    Ok(())
}

#[test]
fn account_config_normalizes_uta_and_rejects_classic_account() -> TestResult {
    let server = MockBybitServer::start(vec![
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"marginMode":"ISOLATED_MARGIN","unifiedMarginStatus":3}}"#,
        ),
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"marginMode":"REGULAR_MARGIN","unifiedMarginStatus":"1"}}"#,
        ),
        json_ok(
            r#"{"retCode":0,"retMsg":"OK","result":{"marginMode":"REGULAR_MARGIN","unifiedMarginStatus":1}}"#,
        ),
    ])?;
    let broker = build_broker(&server.origin)?;
    let rt = runtime()?;
    let clock = fixed_clock()?;
    let scope = bybit_scope(Product::Linear, Mode::Demo);

    let ok_cfg = rt.block_on(broker.bybit_account_config(&scope, &clock, deadline()?))?;
    match ok_cfg {
        Observed::Known(cfg) => {
            assert_eq!(cfg.margin_mode, Some(BybitMarginMode::Isolated));
            assert_eq!(cfg.unified_margin_status, "3");
        }
        Observed::Unknown { reason } => return Err(format!("unexpected unknown: {reason}").into()),
    }

    for _ in 0..2 {
        assert!(matches!(
            rt.block_on(broker.bybit_account_config(&scope, &clock, deadline()?)),
            Err(ConnectorError::Unsupported { ref reason }) if reason == "bybit_classic_account_unsupported"
        ));
    }
    let reqs = server.finish()?;
    assert_eq!(reqs.len(), 3);
    assert!(reqs
        .iter()
        .all(|r| r.path == "/v5/account/info" && r.raw_query.is_empty() && r.sig_valid));
    Ok(())
}

#[test]
fn debug_formatting_never_leaks_api_key_or_secret() -> TestResult {
    let creds = BybitCredentials::new(
        Secret::new(TEST_KEY.to_owned()),
        Secret::new(TEST_SECRET.to_owned()),
    );
    let cfg = BybitConfig::new("http://127.0.0.1:18080", creds);
    let cfg_dump = format!("{cfg:?}");
    let broker = Broker::read_only(BrokerConfig::new().with_bybit(cfg))?;
    let creds2 = BybitCredentials::new(
        Secret::new(TEST_KEY.to_owned()),
        Secret::new(TEST_SECRET.to_owned()),
    );
    let client = BybitOrderClient::new(BybitConfig::new("http://127.0.0.1:18080", creds2))?;
    let combined = format!("{cfg_dump} {broker:?} {client:?}");
    assert!(!combined.contains(TEST_KEY));
    assert!(!combined.contains(TEST_SECRET));
    Ok(())
}
