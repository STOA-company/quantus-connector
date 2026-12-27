//! Integration tests for the builder terminal (Builder Codes, 0 bps default,
//! EIP-712 ApproveBuilderFee builder/validator) and the sub-builder 5-slot hook.
use std::collections::BTreeMap;

use quantus_connector::{
    hl_approve_builder_fee_digest, hl_build_approve_builder_fee_payload,
    hl_format_builder_fee_rate, hl_validate_approve_builder_fee_payload, HlBuilderMarketKind,
    HlBuilderOptInConfig, HlEnv, HL_ENV_BUILDER_ADDRESS, HL_ENV_BUILDER_FEE_TENTHS_BPS,
    HL_MAX_PERP_BUILDER_FEE_TENTHS_BP, HL_MAX_SPOT_BUILDER_FEE_TENTHS_BP, HL_ZERO_ADDRESS,
};
use serde_json::{json, Value};

use crate::support::{TestResult, TEST_BUILDER_ADDR};

fn env_lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let mut map = BTreeMap::new();
    for (k, v) in pairs {
        map.insert((*k).to_owned(), (*v).to_owned());
    }
    move |k: &str| map.get(k).cloned()
}

#[test]
fn market_kind_defaults_and_caps_use_exact_integer_constants() {
    assert_eq!(HL_MAX_PERP_BUILDER_FEE_TENTHS_BP, 100);
    assert_eq!(HL_MAX_SPOT_BUILDER_FEE_TENTHS_BP, 1_000);
    assert_eq!(HlBuilderMarketKind::Perp.max_fee_tenths_bp(), 100);
    assert_eq!(HlBuilderMarketKind::Spot.max_fee_tenths_bp(), 1_000);
    assert_eq!(hl_format_builder_fee_rate(20), "0.02%");
    assert_eq!(hl_format_builder_fee_rate(50), "0.05%");
    assert_eq!(hl_format_builder_fee_rate(100), "0.1%");
    assert_eq!(hl_format_builder_fee_rate(1_000), "1%");
}

#[test]
fn env_lookup_defaults_off_and_rejects_partial_or_invalid() -> TestResult {
    assert!(
        HlBuilderOptInConfig::from_env_lookup(HlBuilderMarketKind::Perp, env_lookup(&[]))?
            .is_none()
    );
    let blank = HlBuilderOptInConfig::from_env_lookup(
        HlBuilderMarketKind::Spot,
        env_lookup(&[
            (HL_ENV_BUILDER_ADDRESS, "   "),
            (HL_ENV_BUILDER_FEE_TENTHS_BPS, ""),
        ]),
    )?;
    assert!(blank.is_none());

    for partial in [
        vec![(HL_ENV_BUILDER_ADDRESS, TEST_BUILDER_ADDR)],
        vec![(HL_ENV_BUILDER_FEE_TENTHS_BPS, "20")],
    ] {
        let res =
            HlBuilderOptInConfig::from_env_lookup(HlBuilderMarketKind::Perp, env_lookup(&partial));
        assert_eq!(
            res.err().map(|e| e.reason).as_deref(),
            Some("hl_builder_env_partial_config")
        );
    }

    for bad_fee in ["0", "-1", "2.5", "abc", "+20", "101"] {
        let res = HlBuilderOptInConfig::from_env_lookup(
            HlBuilderMarketKind::Perp,
            env_lookup(&[
                (HL_ENV_BUILDER_ADDRESS, TEST_BUILDER_ADDR),
                (HL_ENV_BUILDER_FEE_TENTHS_BPS, bad_fee),
            ]),
        );
        assert!(res.is_err(), "expected error for bad_fee={bad_fee}");
    }

    let zero_addr = HlBuilderOptInConfig::from_env_lookup(
        HlBuilderMarketKind::Perp,
        env_lookup(&[
            (HL_ENV_BUILDER_ADDRESS, HL_ZERO_ADDRESS),
            (HL_ENV_BUILDER_FEE_TENTHS_BPS, "20"),
        ]),
    );
    assert!(zero_addr.is_err());

    let upper_addr = TEST_BUILDER_ADDR.to_uppercase().replace("0X", "0x");
    let cfg = HlBuilderOptInConfig::from_env_lookup(
        HlBuilderMarketKind::Perp,
        env_lookup(&[
            (HL_ENV_BUILDER_ADDRESS, &upper_addr),
            (HL_ENV_BUILDER_FEE_TENTHS_BPS, "20"),
        ]),
    )?
    .ok_or("expected opt-in perp config")?;
    assert_eq!(cfg.max_fee_rate_percent_str(), "0.02%");
    assert_eq!(cfg.to_perp_builder_config()?.fee_tenths_bp, 20);

    let spot = HlBuilderOptInConfig::from_env_lookup(
        HlBuilderMarketKind::Spot,
        env_lookup(&[
            (HL_ENV_BUILDER_ADDRESS, TEST_BUILDER_ADDR),
            (HL_ENV_BUILDER_FEE_TENTHS_BPS, "1000"),
        ]),
    )?
    .ok_or("expected opt-in spot config")?;
    assert_eq!(spot.max_fee_rate_percent_str(), "1%");
    assert!(spot.to_perp_builder_config().is_err());

    let over_spot = HlBuilderOptInConfig::from_env_lookup(
        HlBuilderMarketKind::Spot,
        env_lookup(&[
            (HL_ENV_BUILDER_ADDRESS, TEST_BUILDER_ADDR),
            (HL_ENV_BUILDER_FEE_TENTHS_BPS, "1001"),
        ]),
    );
    assert_eq!(
        over_spot.err().map(|e| e.reason).as_deref(),
        Some("hl_builder_fee_exceeds_spot_cap")
    );
    Ok(())
}

#[test]
fn approve_builder_fee_payload_matches_eip712_digest_and_detects_tampering() -> TestResult {
    let payload = hl_build_approve_builder_fee_payload(
        HlEnv::Testnet,
        HlBuilderMarketKind::Perp,
        TEST_BUILDER_ADDR,
        20,
        1_763_769_600_000,
    )?;
    let expected = hl_approve_builder_fee_digest(
        HlEnv::Testnet,
        "0.02%",
        TEST_BUILDER_ADDR,
        1_763_769_600_000,
    )?;
    assert_eq!(payload.digest_hex, format!("0x{}", hex::encode(expected)));
    assert_eq!(
        payload
            .typed_data
            .get("primaryType")
            .and_then(Value::as_str),
        Some("HyperliquidTransaction:ApproveBuilderFee")
    );
    assert_eq!(
        payload
            .typed_data
            .pointer("/message/hyperliquidChain")
            .and_then(Value::as_str),
        Some("Testnet")
    );
    assert_eq!(
        payload
            .typed_data
            .pointer("/message/maxFeeRate")
            .and_then(Value::as_str),
        Some("0.02%")
    );
    assert_eq!(
        payload
            .exchange_action
            .get("signatureChainId")
            .and_then(Value::as_str),
        Some("0x66eee")
    );
    hl_validate_approve_builder_fee_payload(&payload)?;

    let mut bad_digest = payload.clone();
    bad_digest.digest_hex = format!("0x{}", "00".repeat(32));
    assert_eq!(
        hl_validate_approve_builder_fee_payload(&bad_digest)
            .err()
            .map(|e| e.reason)
            .as_deref(),
        Some("hl_builder_approve_digest_mismatch")
    );

    let mut bad_chain = payload.clone();
    if let Some(slot) = bad_chain
        .typed_data
        .pointer_mut("/message/hyperliquidChain")
    {
        *slot = json!("Mainnet");
    }
    assert!(hl_validate_approve_builder_fee_payload(&bad_chain).is_err());

    let mut bad_sig_chain = payload;
    if let Some(slot) = bad_sig_chain.exchange_action.get_mut("signatureChainId") {
        *slot = json!("0x1");
    }
    assert!(hl_validate_approve_builder_fee_payload(&bad_sig_chain).is_err());
    Ok(())
}
