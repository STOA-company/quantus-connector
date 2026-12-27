//! Opt-in official NH mock server: origin, account type, and brand guards stay strict (0 HTTP).
//! No test dials a real host; shared helpers are reused by `official_mock_scope_tests`.
use std::{fmt::Display, time::Duration};

use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Secret,
};
use time::OffsetDateTime;

use crate::{
    adapters::nh::{
        auth::{issue_nh_token, NhCredentials, NhTokenIssueRequest},
        env::{NhBrand, NhEnv},
        mock_origin::{validate_nh_reconcile_origins, validate_nh_token_issue_origin},
        types::NhConfig,
    },
    core::ReadOnly,
    Broker, BrokerConfig, ConnectorError, IntentKey, Market, Mode, NhOrderClient, OrderSide,
    Product, Scope, Venue,
};

pub(super) type TestResult = Result<(), Box<dyn std::error::Error>>;

pub(super) const ALIAS: &str = "acct-nh-open";
#[cfg(test)]
pub(super) const LOOP: &str = "http://127.0.0.1:8080";
pub(super) const BRANDS: [NhBrand; 2] = [NhBrand::NhPlug, NhBrand::N2Plug];

fn domain(brand: NhBrand) -> &'static str {
    match brand {
        NhBrand::NhPlug => "nhplug.com",
        NhBrand::N2Plug => "n2plug.com",
    }
}

pub(super) fn other(brand: NhBrand) -> NhBrand {
    match brand {
        NhBrand::NhPlug => NhBrand::N2Plug,
        NhBrand::N2Plug => NhBrand::NhPlug,
    }
}

pub(super) fn cfg(
    base: &str,
    auth: Option<&str>,
    brand: NhBrand,
    env: NhEnv,
    acct: &str,
) -> NhConfig {
    let credentials = NhCredentials::new(
        Secret::new("nh-open-app-key".to_owned()),
        Secret::new("nh-open-access-token".to_owned()),
    );
    let config = NhConfig::new(base, Secret::new("00000000000".to_owned()), credentials)
        .with_env(env)
        .with_brand(brand)
        .with_acct_type(acct)
        .with_bound_account_ref(ALIAS)
        .with_dry_run(false)
        .with_allow_official_mock_server(true);
    match auth {
        Some(url) => config.with_auth_base_url(url),
        None => config,
    }
}

pub(super) fn refused<T, E: Display>(result: Result<T, E>, reason: &str) -> bool {
    result.err().is_some_and(|e| e.to_string().contains(reason))
}

pub(super) fn broker(config: NhConfig) -> Result<Broker<ReadOnly>, ConnectorError> {
    Broker::read_only(BrokerConfig::new().with_nh(config))
}

pub(super) fn runtime() -> Result<tokio::runtime::Runtime, std::io::Error> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub(super) fn clock() -> Result<FixedClock, Box<dyn std::error::Error>> {
    let at = OffsetDateTime::from_unix_timestamp(1_790_000_000)?;
    Ok(FixedClock(UtcInstant::from_offset(at)?))
}

pub(super) fn deadline() -> Result<Deadline, &'static str> {
    Deadline::after(Duration::from_secs(3)).ok_or("deadline overflow")
}

pub(super) fn key(leg_seq: u32) -> IntentKey {
    IntentKey {
        round_id: "round-nh-open".to_owned(),
        account_id: ALIAS.to_owned(),
        strategy_run_id: "strat-nh-open".to_owned(),
        instrument_id: "005930".to_owned(),
        side: OrderSide::Buy,
        leg_seq,
    }
}

pub(super) fn scope(mode: Mode) -> Scope {
    Scope {
        venue: Venue::Nh,
        account_ref: ALIAS.to_owned(),
        market: Market::Kr,
        product: Product::Spot,
        mode,
        request_id: "req-nh-open".to_owned(),
    }
}

pub(super) fn token_request(
    origin: &str,
    brand: NhBrand,
    env: NhEnv,
    allow: bool,
) -> NhTokenIssueRequest {
    let key = Secret::new("nh-open-app-key".to_owned());
    let secret = Secret::new("nh-open-app-secret".to_owned());
    NhTokenIssueRequest::mock(origin, key, secret)
        .with_brand(brand)
        .with_env(env)
        .with_allow_official_mock_server(allow)
}

pub(super) fn token_refused(
    req: &NhTokenIssueRequest,
    reason: &str,
) -> Result<bool, Box<dyn std::error::Error>> {
    let result = runtime()?.block_on(issue_nh_token(req, &clock()?, deadline()?));
    Ok(refused(result, reason))
}

#[test]
fn default_without_opt_in_refuses_official_mock_hosts() -> TestResult {
    for brand in BRANDS {
        let (mock, api) = (brand.mock_order_base_url(), brand.prod_api_base_url());
        for auth in [None, Some(mock), Some(api)] {
            let build =
                || cfg(mock, auth, brand, NhEnv::Mock, "03").with_allow_official_mock_server(false);
            assert!(refused(broker(build()), "nh_prod_host_forbidden"));
            assert!(refused(
                NhOrderClient::new(build()),
                "nh_prod_host_forbidden"
            ));
        }
        for origin in [mock, api] {
            let req = token_request(origin, brand, NhEnv::Mock, false);
            assert!(token_refused(&req, "nh_prod_host_forbidden")?);
        }
    }
    Ok(())
}

#[test]
fn opt_in_accepts_only_the_brands_own_official_mock_pair() {
    for brand in BRANDS {
        let (mock, api) = (brand.mock_order_base_url(), brand.prod_api_base_url());
        for auth in [None, Some(mock), Some(api)] {
            assert!(broker(cfg(mock, auth, brand, NhEnv::Mock, "03")).is_ok());
            assert!(NhOrderClient::new(cfg(mock, auth, brand, NhEnv::Mock, "03")).is_ok());
            let auth_origin = auth.unwrap_or(mock);
            assert!(
                validate_nh_reconcile_origins(NhEnv::Mock, brand, mock, auth_origin, true).is_ok()
            );
        }
        assert!(validate_nh_token_issue_origin(NhEnv::Mock, brand, api, true).is_ok());
        assert!(validate_nh_token_issue_origin(NhEnv::Mock, brand, mock, true).is_err());
        assert!(validate_nh_token_issue_origin(NhEnv::Mock, other(brand), api, true).is_err());
        assert!(broker(cfg(LOOP, None, brand, NhEnv::Mock, "03")).is_ok());
    }
}

#[test]
fn non_mock_account_types_are_refused_with_opt_in() {
    for brand in BRANDS {
        let mock = brand.mock_order_base_url();
        for acct in ["01", "02", "99", ""] {
            let reason = "nh_mock_acct_type_must_be_03";
            let (read, write) = (
                cfg(mock, None, brand, NhEnv::Mock, acct),
                cfg(mock, None, brand, NhEnv::Mock, acct),
            );
            assert!(refused(broker(read), reason));
            assert!(refused(NhOrderClient::new(write), reason));
        }
    }
}

#[cfg(test)]
#[test]
fn crossed_tampered_and_mixed_origins_are_refused_with_opt_in() {
    for brand in BRANDS {
        let d = domain(brand);
        let (mock, foreign) = (brand.mock_order_base_url(), other(brand));
        let tampered = [
            format!("http://moapi.{d}:8443"),
            format!("https://moapi.{d}"),
            format!("https://moapi.{d}:443"),
            format!("https://moapi.{d}:8444"),
            format!("https://evil.moapi.{d}:8443"),
            format!("https://user:@moapi.{d}:8443"),
            "https://example.com".to_owned(),
            foreign.mock_order_base_url().to_owned(),
            foreign.prod_api_base_url().to_owned(),
            brand.prod_api_base_url().to_owned(),
        ];
        for base in &tampered {
            let (read, write) = (
                cfg(base, None, brand, NhEnv::Mock, "03"),
                cfg(base, None, brand, NhEnv::Mock, "03"),
            );
            assert!(broker(read).is_err(), "{base}");
            assert!(NhOrderClient::new(write).is_err(), "{base}");
        }
        let bad_pairs = [
            (LOOP, brand.prod_api_base_url()),
            (mock, LOOP),
            (mock, foreign.prod_api_base_url()),
            (mock, foreign.mock_order_base_url()),
            (mock, "https://example.com"),
        ];
        for (base, auth) in bad_pairs {
            let (read, write) = (
                cfg(base, Some(auth), brand, NhEnv::Mock, "03"),
                cfg(base, Some(auth), brand, NhEnv::Mock, "03"),
            );
            assert!(broker(read).is_err(), "{base} {auth}");
            assert!(NhOrderClient::new(write).is_err(), "{base} {auth}");
        }
        let mixed = validate_nh_reconcile_origins(NhEnv::Mock, brand, mock, LOOP, true);
        assert!(refused(mixed, "nh_read_origins_must_match"));
    }
}

#[test]
fn prod_api_base_with_loopback_auth_is_refused_as_prod_host() {
    for brand in BRANDS {
        let build = || {
            cfg(
                brand.prod_api_base_url(),
                Some(LOOP),
                brand,
                NhEnv::Mock,
                "03",
            )
        };
        assert!(refused(broker(build()), "nh_prod_host_forbidden"));
        assert!(refused(
            NhOrderClient::new(build()),
            "nh_prod_host_forbidden"
        ));
    }
}
