//! Unit tests for Toss 5-layer Prod/Live blocking, DST session boundaries, and secret redaction.
use std::time::Duration;

use qb_http_client::StatusCode;
use qb_types::{
    time::{Deadline, FixedClock, UtcInstant},
    Secret,
};
use time::{Date, Month, OffsetDateTime, PrimitiveDateTime, Time, UtcOffset};

use crate::{
    adapters::toss::{
        env::{
            reject_toss_live_mode, reject_toss_prod_env, toss_is_valid_kr_symbol,
            toss_is_valid_us_symbol, toss_validate_account_seq, TossEnv,
        },
        errors::{classify_toss_write_http_error, toss_sanitize_error_code, TossWriteHttpError},
        http::{validate_toss_read_scope, TossCredentials, TossTransport},
        order::TossOrderError,
        order_client::TossOrderClient,
        order_gate::validate_toss_write_scope,
        session::in_toss_us_fractional_session,
        TossAdapter, TossConfig,
    },
    core::{ConnectorError, Market, Mode, Product, Scope, Venue},
};

const SYNTH_ORIGIN: &str = "https://toss.mock.invalid";
const SYNTH_TOKEN: &str = "synth-secret-bearer-token-9999";

fn utc(
    year: i32,
    month: Month,
    day: u8,
    hour: u8,
    min: u8,
    sec: u8,
) -> Result<UtcInstant, Box<dyn std::error::Error>> {
    let dt = PrimitiveDateTime::new(
        Date::from_calendar_date(year, month, day)?,
        Time::from_hms(hour, min, sec)?,
    )
    .assume_offset(UtcOffset::UTC);
    Ok(UtcInstant::from_offset(dt)?)
}

fn demo_scope(market: Market, mode: Mode) -> Scope {
    Scope {
        venue: Venue::Toss,
        account_ref: "acct-toss-unit-01".to_owned(),
        market,
        product: Product::Spot,
        mode,
        request_id: "req-toss-unit-01".to_owned(),
    }
}

fn cfg(env: TossEnv, account_seq: u64) -> TossConfig {
    TossConfig::new(
        env,
        SYNTH_ORIGIN,
        TossCredentials::new(Secret::new(SYNTH_TOKEN.to_owned())),
        account_seq,
    )
}

#[test]
fn five_layer_prod_and_live_mode_blocking_rejects_without_network(
) -> Result<(), Box<dyn std::error::Error>> {
    let forbidden_cfg = ConnectorError::InvalidConfig {
        reason: "toss_live_mode_forbidden".to_owned(),
    };
    let forbidden_unsup = ConnectorError::Unsupported {
        reason: "toss_live_mode_forbidden".to_owned(),
    };
    // Layer 1 (HTTP creation), Layer 3 (TossAdapter::new), Layer 4 (TossOrderClient::new)
    assert_eq!(
        TossTransport::new(cfg(TossEnv::Prod, 7)).err(),
        Some(forbidden_cfg.clone())
    );
    assert_eq!(
        TossAdapter::new(cfg(TossEnv::Prod, 7)).err(),
        Some(forbidden_cfg)
    );
    assert_eq!(
        TossOrderClient::new(cfg(TossEnv::Prod, 7)).err(),
        Some(TossOrderError::InvalidConfig {
            reason: "toss_live_mode_forbidden".to_owned(),
        })
    );
    // Layer 2 (pre-send HTTP gate)
    let transport = TossTransport::new(cfg(TossEnv::Mock, 7))?;
    let rt = tokio::runtime::Builder::new_current_thread().build()?;
    let clock = FixedClock(utc(2026, Month::October, 16, 14, 0, 0)?);
    let deadline = Deadline::after(Duration::from_secs(2)).ok_or("deadline")?;
    assert_eq!(
        rt.block_on(transport.get_json(Mode::Live, "/api/v1/holdings", &[], &clock, deadline))
            .err(),
        Some(forbidden_unsup.clone())
    );
    assert_eq!(
        rt.block_on(transport.post_raw(Mode::Live, "/api/v1/orders", None, deadline))
            .err(),
        Some(forbidden_unsup.clone())
    );
    // Layer 5 (read & write scope inspection)
    assert_eq!(
        validate_toss_read_scope(&demo_scope(Market::Kr, Mode::Demo), TossEnv::Prod, false),
        Err(forbidden_unsup.clone())
    );
    assert_eq!(
        validate_toss_read_scope(&demo_scope(Market::Kr, Mode::Live), TossEnv::Mock, false),
        Err(forbidden_unsup)
    );
    let policy_err = Err(TossOrderError::PolicyRejected {
        reason: "toss_live_mode_forbidden".to_owned(),
    });
    assert_eq!(
        validate_toss_write_scope(
            &demo_scope(Market::Kr, Mode::Demo),
            TossEnv::Prod,
            false,
            false,
            false,
            false,
        ),
        policy_err
    );
    assert_eq!(
        validate_toss_write_scope(
            &demo_scope(Market::Kr, Mode::Live),
            TossEnv::Mock,
            false,
            false,
            false,
            false,
        ),
        policy_err
    );
    assert!(reject_toss_prod_env(TossEnv::Prod).is_err());
    assert!(reject_toss_live_mode(Mode::Live, TossEnv::Mock).is_err());
    assert!(reject_toss_live_mode(Mode::Demo, TossEnv::Prod).is_err());
    Ok(())
}

#[test]
fn config_defaults_account_seq_symbol_rules_and_secret_redaction(
) -> Result<(), Box<dyn std::error::Error>> {
    let default_cfg = cfg(TossEnv::Mock, 7);
    assert!(!default_cfg.allow_us_pilot && !default_cfg.allow_us_fractional && default_cfg.dry_run);
    assert!(!format!("{default_cfg:?}").contains(SYNTH_TOKEN));
    let client = TossOrderClient::new(default_cfg)?;
    assert!(!format!("{client:?}").contains(SYNTH_TOKEN));
    assert_eq!(
        toss_validate_account_seq(0),
        Err(ConnectorError::InvalidConfig {
            reason: "toss_invalid_account_seq".to_owned(),
        })
    );
    assert_eq!(toss_validate_account_seq(7), Ok(7));
    assert!(toss_is_valid_kr_symbol("005930"));
    assert!(!toss_is_valid_kr_symbol("00593") && !toss_is_valid_kr_symbol("00593A"));
    assert!(toss_is_valid_us_symbol("F") && toss_is_valid_us_symbol("BRK.B"));
    assert!(toss_is_valid_us_symbol("A123456789") && !toss_is_valid_us_symbol("A1234567890"));
    assert!(!toss_is_valid_us_symbol("005930") && !toss_is_valid_us_symbol("aapl"));
    Ok(())
}

#[test]
fn fractional_session_dst_transitions_weekends_and_kst() -> Result<(), Box<dyn std::error::Error>> {
    // 2026-03-08 Spring Forward (EST UTC-5 -> EDT UTC-4 at 07:00 UTC);
    // 2026-11-01 Fall Back (EDT UTC-4 -> EST UTC-5 at 06:00 UTC).
    let cases = [
        (2026, Month::March, 6, 14, 29, 59, false),
        (2026, Month::March, 6, 14, 30, 0, true),
        (2026, Month::March, 6, 19, 59, 59, true),
        (2026, Month::March, 6, 20, 0, 0, false),
        (2026, Month::March, 9, 13, 29, 59, false),
        (2026, Month::March, 9, 13, 30, 0, true),
        (2026, Month::March, 9, 18, 59, 59, true),
        (2026, Month::March, 9, 19, 0, 0, false),
        (2026, Month::October, 30, 13, 30, 0, true),
        (2026, Month::October, 30, 19, 0, 0, false),
        (2026, Month::November, 2, 13, 30, 0, false),
        (2026, Month::November, 2, 14, 30, 0, true),
        (2026, Month::November, 2, 19, 30, 0, true),
        (2026, Month::November, 2, 20, 0, 0, false),
        (2026, Month::October, 17, 15, 0, 0, false),
        (2026, Month::October, 18, 15, 0, 0, false),
    ];
    for (year, month, day, hour, min, sec, expected) in cases {
        let ts = utc(year, month, day, hour, min, sec)?;
        assert_eq!(in_toss_us_fractional_session(ts), expected);
    }
    let kst_dt = PrimitiveDateTime::new(
        Date::from_calendar_date(2026, Month::October, 16)?,
        Time::from_hms(23, 30, 0)?,
    )
    .assume_offset(UtcOffset::from_hms(9, 0, 0)?);
    assert!(in_toss_us_fractional_session(UtcInstant::from_offset(
        kst_dt
    )?));
    assert_eq!(
        OffsetDateTime::from_unix_timestamp(kst_dt.unix_timestamp())?.hour(),
        14
    );
    Ok(())
}

#[test]
fn write_error_classification_sanitizes_codes_and_hides_vendor_messages() {
    assert_eq!(
        toss_sanitize_error_code("E123_abc-9"),
        Some("E123_abc-9".to_owned())
    );
    assert_eq!(toss_sanitize_error_code(""), None);
    assert_eq!(toss_sanitize_error_code(&"a".repeat(41)), None);
    assert_eq!(toss_sanitize_error_code("bad code!"), None);

    let secret_msg = br#"{"error":{"code":"insufficient-buying-power","message":"SENSITIVE_MSG"}}"#;
    let rejected = classify_toss_write_http_error(StatusCode::UNPROCESSABLE_ENTITY, secret_msg);
    assert_eq!(
        rejected,
        TossWriteHttpError::Rejected {
            status_code: 422,
            code: Some("insufficient-buying-power".to_owned()),
        }
    );
    assert!(!format!("{rejected:?}").contains("SENSITIVE_MSG"));
    let bad_code = br#"{"error":{"code":"has space!","message":"SENSITIVE_MSG"}}"#;
    assert_eq!(
        classify_toss_write_http_error(StatusCode::BAD_REQUEST, bad_code),
        TossWriteHttpError::Rejected {
            status_code: 400,
            code: None,
        }
    );
    for (status, body) in [
        (
            StatusCode::REQUEST_TIMEOUT,
            br#"{"error":{"code":"request-timeout"}}"#.as_slice(),
        ),
        (
            StatusCode::CONFLICT,
            br#"{"error":{"code":"request-in-progress"}}"#.as_slice(),
        ),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            br#"{"error":{"code":"idempotency-key-conflict"}}"#.as_slice(),
        ),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            br#"{"error":{"code":"internal-error"}}"#.as_slice(),
        ),
    ] {
        assert!(matches!(
            classify_toss_write_http_error(status, body),
            TossWriteHttpError::Unknown { .. }
        ));
    }
}
