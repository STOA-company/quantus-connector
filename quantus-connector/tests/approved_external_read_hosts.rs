//! Default-lock and opt-in acceptance tests for approved external `Broker<ReadOnly>` hosts.
use std::time::Duration;

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Secret,
};
use quantus_connector::{
    BinanceConfig, BinanceCredentials, Broker, BrokerConfig, BybitConfig, BybitCredentials,
    ConnectorError, DbfiConfig, KisAccount, KisConfig, KisCredentials, KiwoomConfig,
    KiwoomCredentials, KiwoomEnv, Market, Mode, Product, Scope, TossConfig, TossCredentials,
    TossEnv, Venue,
};
use time::OffsetDateTime;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn kiwoom_creds() -> KiwoomCredentials {
    KiwoomCredentials::new(
        Secret::new("synth-kiwoom-token".to_owned()),
        Secret::new("synth-kiwoom-appkey".to_owned()),
    )
    .with_expires_dt("20261231235959")
}

fn bybit_creds() -> BybitCredentials {
    BybitCredentials::new(
        Secret::new("synth-bybit-key".to_owned()),
        Secret::new("synth-bybit-secret".to_owned()),
    )
}

fn binance_creds() -> BinanceCredentials {
    BinanceCredentials::new(
        Secret::new("synth-binance-key".to_owned()),
        Secret::new("synth-binance-secret".to_owned()),
    )
}

fn dbfi_cfg(url: &str) -> DbfiConfig {
    DbfiConfig::new(url).with_access_token(Secret::new("synth-dbfi-token".to_owned()))
}

fn toss_cfg(env: TossEnv, url: &str) -> TossConfig {
    TossConfig::new(
        env,
        url,
        TossCredentials::new(Secret::new("synth-toss-token".to_owned())),
        77,
    )
}

fn kis_cfg(url: &str) -> KisConfig {
    KisConfig::new(
        url,
        KisCredentials::new(
            Secret::new("synth-kis-token".to_owned()),
            Secret::new("synth-kis-appkey".to_owned()),
            Secret::new("synth-kis-appsec".to_owned()),
        ),
        KisAccount::new("00000000", "01"),
    )
}

fn live_scope(venue: Venue, market: Market) -> Scope {
    Scope {
        venue,
        account_ref: "acct-live-neg-01".to_owned(),
        market,
        product: Product::Spot,
        mode: Mode::Live,
        request_id: "req-live-neg-01".to_owned(),
    }
}

#[test]
fn default_configs_reject_all_approved_external_hosts_with_zero_http() {
    let kw_default = KiwoomConfig::new(
        KiwoomEnv::Mock,
        "https://mockapi.kiwoom.com",
        kiwoom_creds(),
    );
    assert!(!kw_default.allow_approved_external_read_hosts);
    assert_eq!(
        Broker::read_only(BrokerConfig::new().with_kiwoom(kw_default)).err(),
        Some(ConnectorError::Unsupported {
            reason: "kiwoom_live_mode_forbidden".to_owned(),
        })
    );
    assert_eq!(
        Broker::read_only(BrokerConfig::new().with_kiwoom(KiwoomConfig::mock(kiwoom_creds())))
            .err(),
        Some(ConnectorError::Unsupported {
            reason: "kiwoom_live_mode_forbidden".to_owned(),
        })
    );

    for url in [
        "https://api-testnet.bybit.com",
        "https://api-demo.bybit.com",
        "https://api.bybit.com",
    ] {
        let cfg = BybitConfig::new(url, bybit_creds());
        assert!(!cfg.allow_approved_external_read_hosts);
        assert_eq!(
            Broker::read_only(BrokerConfig::new().with_bybit(cfg)).err(),
            Some(ConnectorError::InvalidConfig {
                reason: "bybit_forbidden_origin_host".to_owned(),
            })
        );
    }

    for url in [
        "https://testnet.binance.vision",
        "https://demo-fapi.binance.com",
        "https://api.binance.com",
    ] {
        let cfg = BinanceConfig::new(binance_creds()).with_spot_base_url(url);
        assert!(!cfg.allow_approved_external_read_hosts);
        assert_eq!(
            Broker::read_only(BrokerConfig::new().with_binance(cfg)).err(),
            Some(ConnectorError::Unsupported {
                reason: "binance_live_host_forbidden".to_owned(),
            })
        );
    }

    let dbfi = dbfi_cfg("https://openapi.dbsec.co.kr:8443");
    assert!(!dbfi.allow_approved_external_read_hosts);
    assert_eq!(
        Broker::read_only(BrokerConfig::new().with_dbfi(dbfi)).err(),
        Some(ConnectorError::Unsupported {
            reason: "dbfi_prod_host_forbidden".to_owned(),
        })
    );

    let toss = toss_cfg(TossEnv::Mock, "https://openapi.tossinvest.com");
    assert!(!toss.allow_approved_external_read_hosts);
    assert_eq!(
        Broker::read_only(BrokerConfig::new().with_toss(toss)).err(),
        Some(ConnectorError::InvalidConfig {
            reason: "toss_forbidden_origin_host".to_owned(),
        })
    );

    let kis = kis_cfg("https://openapivts.koreainvestment.com:29443");
    assert!(!kis.allow_approved_external_read_hosts);
    assert_eq!(
        Broker::read_only(BrokerConfig::new().with_kis(kis)).err(),
        Some(ConnectorError::InvalidConfig {
            reason: "kis_kr_balance_forbidden_origin_host".to_owned(),
        })
    );
}

#[test]
fn opted_in_readonly_accepts_every_exact_pinned_https_host() {
    for url in ["https://mockapi.kiwoom.com", "https://mockapi.kiwoom.com/"] {
        let cfg = KiwoomConfig::new(KiwoomEnv::Mock, url, kiwoom_creds())
            .with_approved_external_read_hosts(true);
        assert!(Broker::read_only(BrokerConfig::new().with_kiwoom(cfg)).is_ok());
    }
    assert!(Broker::read_only(
        BrokerConfig::new().with_kiwoom(
            KiwoomConfig::mock(kiwoom_creds()).with_approved_external_read_hosts(true)
        )
    )
    .is_ok());

    for url in [
        "https://api-testnet.bybit.com",
        "https://api-demo.bybit.com",
        "https://api.bybit.com",
        "https://api.bybit.com/",
    ] {
        let cfg = BybitConfig::new(url, bybit_creds()).with_approved_external_read_hosts(true);
        assert!(Broker::read_only(BrokerConfig::new().with_bybit(cfg)).is_ok());
    }

    for url in [
        "https://testnet.binance.vision",
        "https://demo-fapi.binance.com",
        "https://api.binance.com",
        "https://api.binance.com/",
    ] {
        let spot = BinanceConfig::new(binance_creds())
            .with_spot_base_url(url)
            .with_approved_external_read_hosts(true);
        let lin = BinanceConfig::new(binance_creds())
            .with_linear_base_url(url)
            .with_approved_external_read_hosts(true);
        assert!(Broker::read_only(BrokerConfig::new().with_binance(spot)).is_ok());
        assert!(Broker::read_only(BrokerConfig::new().with_binance(lin)).is_ok());
    }

    for url in [
        "https://openapi.dbsec.co.kr:8443",
        "https://openapi.dbsec.co.kr:8443/",
    ] {
        let cfg = dbfi_cfg(url).with_approved_external_read_hosts(true);
        assert!(Broker::read_only(BrokerConfig::new().with_dbfi(cfg)).is_ok());
    }

    for url in [
        "https://openapi.tossinvest.com",
        "https://openapi.tossinvest.com/",
    ] {
        let cfg = toss_cfg(TossEnv::Mock, url).with_approved_external_read_hosts(true);
        assert!(Broker::read_only(BrokerConfig::new().with_toss(cfg)).is_ok());
    }

    for url in [
        "https://openapivts.koreainvestment.com:29443",
        "https://openapivts.koreainvestment.com:29443/",
    ] {
        let cfg = kis_cfg(url).with_approved_external_read_hosts(true);
        assert!(Broker::read_only(BrokerConfig::new().with_kis(cfg)).is_ok());
    }
}

#[test]
fn opted_in_readonly_broker_still_blocks_mode_live_with_zero_http() -> TestResult {
    let broker = Broker::read_only(
        BrokerConfig::new()
            .with_kiwoom(
                KiwoomConfig::new(
                    KiwoomEnv::Mock,
                    "https://mockapi.kiwoom.com",
                    kiwoom_creds(),
                )
                .with_approved_external_read_hosts(true),
            )
            .with_bybit(
                BybitConfig::new("https://api-demo.bybit.com", bybit_creds())
                    .with_approved_external_read_hosts(true),
            )
            .with_binance(
                BinanceConfig::new(binance_creds())
                    .with_spot_base_url("https://testnet.binance.vision")
                    .with_approved_external_read_hosts(true),
            )
            .with_dbfi(
                dbfi_cfg("https://openapi.dbsec.co.kr:8443")
                    .with_approved_external_read_hosts(true),
            )
            .with_toss(
                toss_cfg(TossEnv::Mock, "https://openapi.tossinvest.com")
                    .with_approved_external_read_hosts(true),
            )
            .with_kis(
                kis_cfg("https://openapivts.koreainvestment.com:29443")
                    .with_approved_external_read_hosts(true),
            ),
    )?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let ts = UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(1_795_320_000)?)?;
    let clock = FixedClock(ts);
    let deadline = Deadline::after(Duration::from_secs(2)).ok_or("deadline")?;
    for (venue, market) in [
        (Venue::Kiwoom, Market::Kr),
        (Venue::Bybit, Market::Crypto),
        (Venue::Binance, Market::Crypto),
        (Venue::Dbfi, Market::Kr),
        (Venue::Toss, Market::Kr),
        (Venue::Kis, Market::Kr),
    ] {
        let err = rt.block_on(broker.balances(&live_scope(venue, market), &clock, deadline));
        assert!(
            matches!(err, Err(ConnectorError::Unsupported { .. })),
            "venue {venue:?} must reject Mode::Live before any HTTP call, got {err:?}"
        );
    }
    Ok(())
}
