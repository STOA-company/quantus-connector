//! Negative security tests for approved external read hosts: unapproved hosts, Prod envs, and write clients.
use qb_types::Secret;
use quantus_connector::{
    BinanceConfig, BinanceCredentials, BinanceEnv, BinanceOrderClient, BinanceOrderError, Broker,
    BrokerConfig, BybitConfig, BybitCredentials, BybitOrderClient, BybitOrderError, ConnectorError,
    DbfiConfig, DbfiEnv, DbfiOrderClient, DbfiOrderError, KisAccount, KisConfig, KisCredentials,
    KisOrderClient, KiwoomConfig, KiwoomCredentials, KiwoomEnv, KiwoomOrderClient,
    KiwoomOrderError, TossConfig, TossCredentials, TossEnv, TossOrderClient, TossOrderError,
};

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

#[test]
fn opted_in_stock_readonly_rejects_plain_http_subdomains_ports_evil_and_prod() {
    for bad in [
        "http://mockapi.kiwoom.com",
        "https://api.kiwoom.com",
        "https://sub.mockapi.kiwoom.com",
        "https://mockapi.kiwoom.com.",
        "https://mockapi.kiwoom.com:8443",
        "https://evil.example.com",
    ] {
        let cfg = KiwoomConfig::new(KiwoomEnv::Mock, bad, kiwoom_creds())
            .with_approved_external_read_hosts(true);
        assert!(Broker::read_only(BrokerConfig::new().with_kiwoom(cfg)).is_err());
    }
    assert!(Broker::read_only(
        BrokerConfig::new().with_kiwoom(
            KiwoomConfig::new(
                KiwoomEnv::Prod,
                "https://mockapi.kiwoom.com",
                kiwoom_creds()
            )
            .with_approved_external_read_hosts(true),
        )
    )
    .is_err());

    for bad in [
        "http://openapi.dbsec.co.kr:8443",
        "https://openapi.dbsec.co.kr",
        "https://openapi.dbsec.co.kr:443",
        "https://sub.openapi.dbsec.co.kr:8443",
        "https://evil.example.com",
    ] {
        let cfg = dbfi_cfg(bad).with_approved_external_read_hosts(true);
        assert!(Broker::read_only(BrokerConfig::new().with_dbfi(cfg)).is_err());
    }
    assert!(Broker::read_only(
        BrokerConfig::new().with_dbfi(
            dbfi_cfg("https://openapi.dbsec.co.kr:8443")
                .with_env(DbfiEnv::Prod)
                .with_approved_external_read_hosts(true),
        )
    )
    .is_err());

    for bad in [
        "http://openapi.tossinvest.com",
        "https://sub.openapi.tossinvest.com",
        "https://openapi.tossinvest.com.",
        "https://openapi.tossinvest.com:8443",
        "https://evil.example.com",
    ] {
        let cfg = toss_cfg(TossEnv::Mock, bad).with_approved_external_read_hosts(true);
        assert!(Broker::read_only(BrokerConfig::new().with_toss(cfg)).is_err());
    }
    assert_eq!(
        Broker::read_only(
            BrokerConfig::new().with_toss(
                toss_cfg(TossEnv::Prod, "https://openapi.tossinvest.com")
                    .with_approved_external_read_hosts(true),
            )
        )
        .err(),
        Some(ConnectorError::InvalidConfig {
            reason: "toss_live_mode_forbidden".to_owned(),
        })
    );

    for bad in [
        "http://openapivts.koreainvestment.com:29443",
        "https://openapi.koreainvestment.com:9443",
        "https://openapivts.koreainvestment.com",
        "https://openapivts.koreainvestment.com:443",
        "https://sub.openapivts.koreainvestment.com:29443",
        "https://evil.example.com",
    ] {
        let cfg = kis_cfg(bad).with_approved_external_read_hosts(true);
        assert_eq!(
            Broker::read_only(BrokerConfig::new().with_kis(cfg)).err(),
            Some(ConnectorError::InvalidConfig {
                reason: "kis_kr_balance_forbidden_origin_host".to_owned(),
            })
        );
    }
}

#[test]
fn opted_in_crypto_readonly_rejects_plain_http_subdomains_ports_evil_and_prod() {
    for bad in [
        "http://api.bybit.com",
        "http://api-testnet.bybit.com",
        "https://sub.api.bybit.com",
        "https://api.bybit.com.",
        "https://api.bybit.com:8443",
        "https://evil.example.com",
    ] {
        let cfg = BybitConfig::new(bad, bybit_creds()).with_approved_external_read_hosts(true);
        assert!(Broker::read_only(BrokerConfig::new().with_bybit(cfg)).is_err());
    }

    for bad in [
        "http://testnet.binance.vision",
        "http://api.binance.com",
        "https://fapi.binance.com",
        "https://sub.api.binance.com",
        "https://api.binance.com.",
        "https://api.binance.com:8443",
        "https://evil.example.com",
    ] {
        let cfg = BinanceConfig::new(binance_creds())
            .with_spot_base_url(bad)
            .with_approved_external_read_hosts(true);
        assert!(Broker::read_only(BrokerConfig::new().with_binance(cfg)).is_err());
    }
    assert!(Broker::read_only(
        BrokerConfig::new().with_binance(
            BinanceConfig::new(binance_creds())
                .with_env(BinanceEnv::Prod)
                .with_spot_base_url("https://api.binance.com")
                .with_approved_external_read_hosts(true),
        )
    )
    .is_err());
}

#[test]
fn stock_order_clients_hard_reject_approved_external_hosts_even_when_opted_in() {
    let kw_cfg = KiwoomConfig::new(
        KiwoomEnv::Mock,
        "https://mockapi.kiwoom.com",
        kiwoom_creds(),
    )
    .with_approved_external_read_hosts(true);
    assert_eq!(
        KiwoomOrderClient::new(kw_cfg).err(),
        Some(KiwoomOrderError::PreSendRejected {
            reason: "kiwoom_live_mode_forbidden".to_owned(),
        })
    );
    assert_eq!(
        KiwoomOrderClient::new(
            KiwoomConfig::mock(kiwoom_creds()).with_approved_external_read_hosts(true)
        )
        .err(),
        Some(KiwoomOrderError::PreSendRejected {
            reason: "kiwoom_live_mode_forbidden".to_owned(),
        })
    );

    let dbfi = dbfi_cfg("https://openapi.dbsec.co.kr:8443")
        .with_demo_verified(true)
        .with_dry_run(false)
        .with_approved_external_read_hosts(true);
    assert_eq!(
        DbfiOrderClient::new(dbfi).err(),
        Some(DbfiOrderError::PreSendRejected {
            reason: "dbfi_prod_host_forbidden".to_owned(),
        })
    );

    let toss_mock = toss_cfg(TossEnv::Mock, "https://openapi.tossinvest.com")
        .with_dry_run(false)
        .with_approved_external_read_hosts(true);
    assert_eq!(
        TossOrderClient::new(toss_mock).err(),
        Some(TossOrderError::InvalidConfig {
            reason: "toss_forbidden_origin_host".to_owned(),
        })
    );
    let toss_prod = toss_cfg(TossEnv::Prod, "https://openapi.tossinvest.com")
        .with_approved_external_read_hosts(true);
    assert_eq!(
        TossOrderClient::new(toss_prod).err(),
        Some(TossOrderError::InvalidConfig {
            reason: "toss_live_mode_forbidden".to_owned(),
        })
    );

    let kis_vts = kis_cfg("https://openapivts.koreainvestment.com:29443")
        .with_approved_external_read_hosts(true);
    assert_eq!(
        KisOrderClient::new(kis_vts).err(),
        Some(ConnectorError::InvalidConfig {
            reason: "kis_kr_balance_forbidden_origin_host".to_owned(),
        })
    );
}

#[test]
fn crypto_order_clients_hard_reject_approved_external_hosts_even_when_opted_in() {
    for url in [
        "https://api-testnet.bybit.com",
        "https://api-demo.bybit.com",
        "https://api.bybit.com",
    ] {
        let cfg = BybitConfig::new(url, bybit_creds()).with_approved_external_read_hosts(true);
        assert_eq!(
            BybitOrderClient::new(cfg).err(),
            Some(BybitOrderError::InvalidConfig {
                reason: "bybit_forbidden_origin_host".to_owned(),
            })
        );
    }

    for url in [
        "https://testnet.binance.vision",
        "https://demo-fapi.binance.com",
        "https://api.binance.com",
    ] {
        let spot_cfg = BinanceConfig::new(binance_creds())
            .with_spot_base_url(url)
            .with_approved_external_read_hosts(true);
        assert_eq!(
            BinanceOrderClient::new(spot_cfg).err(),
            Some(BinanceOrderError::PreSendRejected {
                reason: "binance_live_host_forbidden".to_owned(),
            })
        );
        let lin_cfg = BinanceConfig::new(binance_creds())
            .with_linear_base_url(url)
            .with_approved_external_read_hosts(true);
        assert_eq!(
            BinanceOrderClient::new(lin_cfg).err(),
            Some(BinanceOrderError::PreSendRejected {
                reason: "binance_live_host_forbidden".to_owned(),
            })
        );
    }
}
