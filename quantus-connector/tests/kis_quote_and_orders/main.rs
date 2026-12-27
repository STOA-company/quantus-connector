mod cancel_fault_tests;
mod cancel_tests;
mod gate_tests;
mod ledger;
mod market_notional_tests;
mod order_tests;
mod server;

use qb_types::{Currency, Observed, Price};
use quantus_connector::{Broker, BrokerConfig, ConnectorError, KisHaltStatus, Market, Mode, Venue};

use crate::server::{
    deadline, fixed_clock, http_json_reply, kis_config, kr_instrument, runtime, scope,
    KisKrPriceEnvelope, OrderLoopbackServer, TestResult,
};

struct HaltCase {
    temp: Option<&'static str>,
    code: Option<&'static str>,
    notice: Option<bool>,
    expected: KisHaltStatus,
    tradable: bool,
}

impl HaltCase {
    const fn new(
        temp: Option<&'static str>,
        code: Option<&'static str>,
        notice: Option<bool>,
        expected: KisHaltStatus,
        tradable: bool,
    ) -> Self {
        Self {
            temp,
            code,
            notice,
            expected,
            tradable,
        }
    }
}

fn halt_matrix() -> Vec<HaltCase> {
    use KisHaltStatus::{Halted, Trading, Unknown};
    vec![
        HaltCase::new(Some("N"), Some("00"), None, Trading, true),
        HaltCase::new(Some("Y"), Some("00"), None, Halted, false),
        HaltCase::new(Some("Y"), None, None, Halted, false),
        HaltCase::new(Some("N"), Some("58"), None, Halted, false),
        HaltCase::new(None, Some("58"), None, Halted, false),
        HaltCase::new(Some("N"), Some("51"), None, Unknown, false),
        HaltCase::new(Some("N"), Some("52"), None, Unknown, false),
        HaltCase::new(Some("N"), Some("53"), None, Unknown, false),
        HaltCase::new(None, Some("54"), None, Unknown, false),
        HaltCase::new(None, Some("99"), None, Unknown, false),
        HaltCase::new(None, Some("  "), None, Unknown, false),
        HaltCase::new(Some("maybe"), Some("00"), None, Unknown, false),
        HaltCase::new(None, None, None, Unknown, false),
        HaltCase::new(Some("N"), Some("00"), Some(true), Halted, false),
        HaltCase::new(Some("N"), Some("58"), Some(false), Halted, false),
        HaltCase::new(Some("N"), Some("51"), Some(false), Unknown, false),
        HaltCase::new(Some("N"), None, None, Unknown, false),
        HaltCase::new(Some("N"), None, Some(false), Unknown, false),
        HaltCase::new(None, Some("00"), None, Unknown, false),
        HaltCase::new(None, Some("00"), Some(false), Unknown, false),
        HaltCase::new(Some("N"), Some("00"), Some(false), Trading, true),
    ]
}

#[test]
fn kr_quote_exact_krw_price_and_fail_closed_halt_judgement_matrix() -> TestResult {
    let (clock, expected_ts) = fixed_clock()?;
    let rt = runtime()?;
    let krw = Currency::new("KRW")?;
    let instrument = kr_instrument("005930")?;
    let cases = halt_matrix();

    let mut replies = Vec::with_capacity(cases.len() + 1);
    replies.push(http_json_reply(
        200,
        "OK",
        &KisKrPriceEnvelope::ok("72000", Some("N"), Some("00")),
        "",
    )?);
    for case in &cases {
        replies.push(http_json_reply(
            200,
            "OK",
            &KisKrPriceEnvelope::ok("72000", case.temp, case.code),
            "",
        )?);
    }

    let server = OrderLoopbackServer::start(replies)?;
    let broker = Broker::read_only(BrokerConfig::new().with_kis(kis_config(&server.origin, None)))?;

    let quote_obs = rt.block_on(broker.quote(
        &scope(Market::Kr, Mode::Paper),
        &instrument,
        &clock,
        deadline()?,
    ))?;
    let Observed::Known(quote) = quote_obs else {
        return Err(format!("expected Known quote, got {quote_obs:?}").into());
    };
    assert_eq!(quote.provider, Venue::Kis);
    assert_eq!(quote.price, Price::parse("72000", krw.clone())?);
    assert_eq!(quote.observed_at, expected_ts);

    for case in &cases {
        let obs = rt.block_on(broker.kis_kr_quote_with_halt(
            &scope(Market::Kr, Mode::Demo),
            &instrument,
            case.notice,
            &clock,
            deadline()?,
        ))?;
        let Observed::Known(snap) = obs else {
            return Err(format!("expected Known halt snapshot, got {obs:?}").into());
        };
        assert_eq!(snap.quote.price, Price::parse("72000", krw.clone())?);
        assert_eq!(snap.halt_status, case.expected);
        assert_eq!(snap.is_tradable(), case.tradable);
    }

    let captured = server.finish()?;
    assert_eq!(captured.len(), cases.len() + 1);
    for req in &captured {
        assert_eq!(req.method, "GET");
        assert_eq!(
            req.target,
            "/uapi/domestic-stock/v1/quotations/inquire-price?FID_COND_MRKT_DIV_CODE=J&FID_INPUT_ISCD=005930"
        );
        assert_eq!(req.header("tr_id"), Some("FHKST01010100"));
    }
    Ok(())
}

#[test]
fn kr_quote_rejects_live_mode_zero_http_and_invalid_price_returns_unknown() -> TestResult {
    let (clock, _) = fixed_clock()?;
    let rt = runtime()?;
    let instrument = kr_instrument("005930")?;
    let server = OrderLoopbackServer::start(vec![
        http_json_reply(
            200,
            "OK",
            &KisKrPriceEnvelope::ok("0", Some("N"), Some("00")),
            "",
        )?,
        http_json_reply(
            200,
            "OK",
            &KisKrPriceEnvelope::ok("-10", Some("N"), Some("00")),
            "",
        )?,
        http_json_reply(
            200,
            "OK",
            &KisKrPriceEnvelope::ok("bad", Some("N"), Some("00")),
            "",
        )?,
    ])?;
    let broker = Broker::read_only(BrokerConfig::new().with_kis(kis_config(&server.origin, None)))?;

    let live = rt.block_on(broker.quote(
        &scope(Market::Kr, Mode::Live),
        &instrument,
        &clock,
        deadline()?,
    ));
    assert_eq!(
        live,
        Err(ConnectorError::Unsupported {
            reason: "kis_live_mode_forbidden".to_owned(),
        })
    );

    for expected in [
        "kis_quote_non_positive_stck_prpr",
        "kis_quote_non_positive_stck_prpr",
        "kis_quote_invalid_stck_prpr",
    ] {
        let obs = rt.block_on(broker.quote(
            &scope(Market::Kr, Mode::Paper),
            &instrument,
            &clock,
            deadline()?,
        ))?;
        assert_eq!(
            obs,
            Observed::Unknown {
                reason: expected.to_owned(),
            }
        );
    }
    assert_eq!(server.finish()?.len(), 3);
    Ok(())
}

#[test]
fn kis_credentials_and_config_redact_secrets_in_debug_and_errors() -> TestResult {
    let cfg = kis_config("http://127.0.0.1:9", None);
    let cfg_debug = format!("{cfg:?}");
    assert!(cfg_debug.contains("[REDACTED]"));
    for secret in [
        crate::server::TEST_TOKEN,
        crate::server::TEST_APP_KEY,
        crate::server::TEST_APP_SECRET,
    ] {
        assert!(!cfg_debug.contains(secret));
    }

    let broker = Broker::read_only(BrokerConfig::new().with_kis(cfg))?;
    let broker_debug = format!("{broker:?}");
    for secret in [
        crate::server::TEST_TOKEN,
        crate::server::TEST_APP_KEY,
        crate::server::TEST_APP_SECRET,
    ] {
        assert!(!broker_debug.contains(secret));
    }
    Ok(())
}
