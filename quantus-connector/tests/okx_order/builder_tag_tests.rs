use std::collections::BTreeSet;

use qb_types::Secret;
use quantus_connector::{
    load_okx_builder_tag, ConnectorError, OkxApiKeyCredentials, OkxAuthProfile, OkxBrokerCode,
    OkxConfig, OkxOrderClient, OkxOrderError, OkxOrderType, OKX_AI_BUILDER_TAG_ENV,
};
use serde_json::Value;

use crate::{
    server::{TEST_BROKER_CODE, TEST_KEY, TEST_PASS, TEST_SECRET},
    wire_tests::{api_client, swap_order},
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn load(value: Option<&str>) -> Result<Option<OkxBrokerCode>, ConnectorError> {
    load_okx_builder_tag(|name| {
        assert_eq!(name, OKX_AI_BUILDER_TAG_ENV);
        value.map(str::to_owned)
    })
}

fn auth() -> OkxAuthProfile {
    OkxAuthProfile::ApiKey(OkxApiKeyCredentials::new(
        Secret::new(TEST_KEY.to_owned()),
        Secret::new(TEST_SECRET.to_owned()),
        Secret::new(TEST_PASS.to_owned()),
    ))
}

fn body_keys(raw: &[u8]) -> Result<BTreeSet<String>, Box<dyn std::error::Error>> {
    let body: Value = serde_json::from_slice(raw)?;
    let object = body.as_object().ok_or("order body not an object")?;
    Ok(object.keys().cloned().collect())
}

#[test]
fn okx_builder_tag_env_accepts_valid_and_treats_unset_or_empty_as_none() -> TestResult {
    assert_eq!(load(None)?, None);
    assert_eq!(load(Some(""))?, None);
    for (raw, want) in [
        ("a", "a"),
        ("Abc123", "Abc123"),
        (" Abc123\n", "Abc123"),
        ("ABCDEFGH12345678", "ABCDEFGH12345678"),
    ] {
        assert_eq!(load(Some(raw))?, Some(OkxBrokerCode::parse(want)?));
    }
    Ok(())
}

#[test]
fn okx_builder_tag_env_rejects_malformed_values() {
    for raw in [
        " ",
        "\t\n",
        "ABCDEFGH123456789",
        "has space",
        "bad-tag",
        "bad_tag",
        "tag\"x",
        "태그",
        "tagé",
        "\u{ff21}BC",
    ] {
        assert_eq!(
            load(Some(raw)),
            Err(ConnectorError::InvalidConfig {
                reason: "invalid_okx_ai_builder_tag".to_owned()
            }),
            "{raw:?}"
        );
    }
}

#[test]
fn okx_builder_tag_only_adds_the_tag_field_and_no_fee_field() -> TestResult {
    let origin = "http://127.0.0.1:9";
    // 0% extra fee: the complete key set of a tagged customer order has no fee field.
    let client = OkxOrderClient::new(
        OkxConfig::new(origin, auth()).with_builder_tag(load(Some(TEST_BROKER_CODE))?),
    )?;
    let order = swap_order(OkxOrderType::Limit, Some("40000"), false, None, Vec::new())?;
    let wire = client.build_single_order_wire(&order, None)?;
    let keys = [
        "instId", "ordType", "posSide", "px", "side", "sz", "tag", "tdMode",
    ];
    assert_eq!(body_keys(wire.body())?, keys.map(str::to_owned).into());
    let before = api_client(origin, Some(TEST_BROKER_CODE))?;
    assert_eq!(wire, before.build_single_order_wire(&order, None)?);
    Ok(())
}

#[test]
fn okx_builder_tag_unset_keeps_existing_client_behavior() -> TestResult {
    let origin = "http://127.0.0.1:9";
    let order = swap_order(OkxOrderType::Limit, Some("40000"), false, None, Vec::new())?;
    let none = OkxOrderClient::new(OkxConfig::new(origin, auth()).with_builder_tag(load(None)?))?;
    assert_eq!(
        none.build_single_order_wire(&order, None),
        Err(OkxOrderError::PreSendRejected {
            reason: "missing_okx_broker_code".to_owned()
        })
    );
    let configured = OkxConfig::new(origin, auth())
        .with_broker_code(OkxBrokerCode::parse(TEST_BROKER_CODE)?)
        .with_builder_tag(None);
    assert_eq!(
        configured.broker_code,
        Some(OkxBrokerCode::parse(TEST_BROKER_CODE)?)
    );
    Ok(())
}
