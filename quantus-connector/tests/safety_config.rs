use std::time::Duration;

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Currency, Secret,
};
use quantus_connector::{
    AssetClass, BinanceConfig, BinanceCredentials, Broker, BrokerConfig, ConnectorError,
    DbfiConfig, Instrument, Market, Mode, Product, ReadOnly, Scope, Venue,
};
use time::OffsetDateTime;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn invalid_origin_and_credentials_rejected_at_construction() {
    for bad_origin in [
        "",
        "not-a-url",
        "ftp://127.0.0.1:8080",
        "http://user:pass@127.0.0.1:8080",
        "http://127.0.0.1:8080/prefix",
        "http://127.0.0.1:8080?x=1",
        "http://127.0.0.1:8080#frag",
    ] {
        let res = Broker::read_only(BrokerConfig::new().with_dbfi(DbfiConfig::new(bad_origin)));
        assert!(matches!(res, Err(ConnectorError::InvalidConfig { .. })));
    }

    let empty_key = BinanceCredentials::new(
        Secret::new(String::new()),
        Secret::new("synthetic-secret".to_owned()),
    );
    let res =
        Broker::read_only(BrokerConfig::new().with_binance(
            BinanceConfig::new(empty_key).with_spot_base_url("http://127.0.0.1:8080"),
        ));
    assert!(matches!(res, Err(ConnectorError::InvalidConfig { .. })));

    let empty_secret = BinanceCredentials::new(
        Secret::new("synthetic-key".to_owned()),
        Secret::new(String::new()),
    );
    let res = Broker::read_only(BrokerConfig::new().with_binance(
        BinanceConfig::new(empty_secret).with_spot_base_url("http://127.0.0.1:8080"),
    ));
    assert!(matches!(res, Err(ConnectorError::InvalidConfig { .. })));
}

#[test]
fn unconfigured_and_cross_venue_operations_rejected_without_network() -> TestResult {
    let dt = OffsetDateTime::from_unix_timestamp(1_763_769_600)?;
    let clock = FixedClock(UtcInstant::from_offset(dt)?);
    let deadline = Deadline::after(Duration::from_secs(1)).ok_or("deadline overflow")?;
    let broker: Broker<ReadOnly> = Broker::read_only(BrokerConfig::new())?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    let dbfi_scope = Scope {
        venue: Venue::Dbfi,
        account_ref: "acct-01".to_owned(),
        market: Market::Kr,
        product: Product::Spot,
        mode: Mode::Paper,
        request_id: "req-1".to_owned(),
    };
    let binance_scope = Scope {
        venue: Venue::Binance,
        account_ref: "acct-02".to_owned(),
        market: Market::Crypto,
        product: Product::Spot,
        mode: Mode::Paper,
        request_id: "req-2".to_owned(),
    };
    let instrument = Instrument {
        asset_class: AssetClass::Equity,
        product: Product::Spot,
        market: Market::Kr,
        symbol: "005930".to_owned(),
        exchange: "KRX".to_owned(),
        currency: Currency::new("KRW")?,
    };

    assert!(matches!(
        rt.block_on(broker.quote(&dbfi_scope, &instrument, &clock, deadline)),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(matches!(
        rt.block_on(broker.quote(&binance_scope, &instrument, &clock, deadline)),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(matches!(
        rt.block_on(broker.balances(&binance_scope, &clock, deadline)),
        Err(ConnectorError::Unsupported { .. })
    ));
    assert!(matches!(
        rt.block_on(broker.balances(&dbfi_scope, &clock, deadline)),
        Err(ConnectorError::Unsupported { .. })
    ));
    Ok(())
}
