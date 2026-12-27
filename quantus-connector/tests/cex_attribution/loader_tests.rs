//! Environment loader rules shared by the three venues.
use std::fmt::Debug;

use quantus_connector::{
    load_binance_broker_id, load_bitget_channel_api_code, load_bybit_referer_code, ConnectorError,
    BINANCE_BROKER_ID_ENV, BITGET_CHANNEL_API_CODE_ENV, BYBIT_REFERER_HEADER_ENV,
};

use crate::support::TestResult;

fn env<'a>(name: &'a str, value: Option<&'a str>) -> impl FnMut(&str) -> Option<String> + 'a {
    move |asked| {
        assert_eq!(asked, name);
        value.map(str::to_owned)
    }
}

fn check_loader<T: Debug + PartialEq>(
    load: impl Fn(Option<&str>) -> Result<Option<T>, ConnectorError>,
    max_len: usize,
    reason: &str,
) -> TestResult {
    assert_eq!(load(None)?, None);
    assert_eq!(load(Some(""))?, None);

    let longest = "A".repeat(max_len);
    for valid in ["a", "Test-Code_1", longest.as_str()] {
        let code = load(Some(valid))?;
        assert!(code.is_some(), "{valid}");
        assert!(!format!("{code:?}").contains(&format!("\"{valid}\"")));
    }

    let too_long = "A".repeat(max_len + 1);
    let nbsp_padded_longest = format!("\u{00a0}{longest}");
    for invalid in [
        "Code1\r\n",
        "\nCode1",
        " Code1",
        "Code1 ",
        "   ",
        "Code1\t",
        " ",
        "\r\n",
        "\u{00a0}Code",
        "Code\u{00a0}",
        nbsp_padded_longest.as_str(),
        "코드",
        "\u{ff21}BC",
        "has space",
        "has\ttab",
        "Code\r\nX-Other: 1",
        "nul\0byte",
        "del\u{7f}",
        "dot.code",
        "quote\"code",
        too_long.as_str(),
    ] {
        assert_eq!(
            load(Some(invalid)),
            Err(ConnectorError::InvalidConfig {
                reason: reason.to_owned()
            }),
            "{invalid:?}"
        );
    }
    Ok(())
}

#[test]
fn binance_broker_id_env_is_strict_and_optional() -> TestResult {
    check_loader(
        |value| load_binance_broker_id(env(BINANCE_BROKER_ID_ENV, value)),
        16,
        "invalid_binance_broker_id",
    )
}

#[test]
fn bybit_referer_env_is_strict_and_optional() -> TestResult {
    check_loader(
        |value| load_bybit_referer_code(env(BYBIT_REFERER_HEADER_ENV, value)),
        32,
        "invalid_bybit_referer_header",
    )
}

#[test]
fn bitget_channel_env_is_strict_and_optional() -> TestResult {
    check_loader(
        |value| load_bitget_channel_api_code(env(BITGET_CHANNEL_API_CODE_ENV, value)),
        32,
        "invalid_bitget_channel_api_code",
    )
}

#[test]
fn binance_client_id_is_prefixed_within_36_characters_or_rejected() -> TestResult {
    let code = load_binance_broker_id(|_| Some("TestCode".to_owned()))?.ok_or("no code")?;
    assert_eq!(code.attribute_client_order_id("abc")?, "x-TestCode-abc");
    assert_eq!(
        code.attribute_client_order_id("x-TestCode-abc")?,
        "x-TestCode-abc"
    );
    let fits = "a".repeat(25);
    assert_eq!(code.attribute_client_order_id(&fits)?.len(), 36);
    for invalid in ["", "x-TestCode-", "a b", "a\u{00a0}", &"a".repeat(26)] {
        assert!(
            code.attribute_client_order_id(invalid).is_err(),
            "{invalid:?}"
        );
    }
    Ok(())
}
