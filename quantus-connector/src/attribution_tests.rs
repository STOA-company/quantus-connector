use super::*;
use crate::{
    adapters::{binance, bitget, bybit, okx_order_wire},
    *,
};
use qb_types::{time::UtcInstant, Secret};
use rust_decimal::Decimal;
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn configured() -> Result<BrokerAttribution, ConnectorError> {
    BrokerAttribution::from_env_map(|key| {
        Some(
            match key {
                "CONNECTOR_OKX_BROKER_TAG" => "TestOkx",
                "CONNECTOR_BITGET_CHANNEL_CODE" => "TestBitget",
                "CONNECTOR_BYBIT_REFERER" => "TestBybit",
                "CONNECTOR_BINANCE_BROKER_ID" => "TestBn",
                _ => return None,
            }
            .to_owned(),
        )
    })
}

fn bitget_config() -> BitgetConfig {
    let fixture = || Secret::new(String::from("fixture"));
    BitgetConfig::new("", BitgetCredentials::new(fixture(), fixture(), fixture()))
}

fn bybit_config() -> BybitConfig {
    let fixture = || Secret::new(String::from("fixture"));
    BybitConfig::new("", BybitCredentials::new(fixture(), fixture()))
}

#[test]
fn headers_from_env_and_redacted_debug() -> TestResult {
    let config = configured()?;
    assert!(!format!("{config:?}").contains("Test"));
    let bitget = config.apply_to_bitget(bitget_config())?;
    let headers = bitget::auth::build_public_headers(bitget.broker_id.as_deref())?;
    assert_eq!(
        headers.get("x-channel-api-code").ok_or("missing channel")?,
        "TestBitget"
    );
    let bybit = config.apply_to_bybit(bybit_config())?;
    let headers = bybit::auth::build_public_headers(bybit.referer.as_deref())?;
    assert_eq!(
        headers.get("referer").ok_or("missing referer")?,
        "TestBybit"
    );
    Ok(())
}

#[test]
fn okx_and_binance_order_fields_from_env() -> TestResult {
    let config = configured()?;
    let code = config.resolve_okx_broker_code(None).ok_or("missing tag")?;
    let order = OkxNewOrderRequest {
        inst_id: "BTC-USDT".into(),
        market_spec: OkxOrderMarketSpec::Spot { tgt_ccy: None },
        side: OrderSide::Buy,
        order_type: OkxOrderType::Limit,
        sz: Decimal::ONE,
        px: Some(Decimal::ONE),
        market_reference_px: None,
        cl_ord_id: None,
        attach_algo_ords: vec![],
        caller_tag_override: None,
        rwa_spec: None,
    };
    let bytes = okx_order_wire::serialize_single_order(
        &order,
        Some(OkxSpotTdMode::Cash),
        code.as_str(),
        None,
    )?;
    let payload: Value = serde_json::from_slice(&bytes)?;
    assert_eq!(payload.get("tag"), Some(&json!("TestOkx")));

    let scope = Scope {
        venue: Venue::Binance,
        account_ref: "fixture".into(),
        market: Market::Crypto,
        product: Product::Spot,
        mode: Mode::Paper,
        request_id: "request".into(),
    };
    let mut request =
        BinanceNewOrderRequest::spot_limit("BTC/USDT", OrderSide::Buy, Decimal::ONE, Decimal::ONE);
    let symbol = binance::types::parse_binance_symbol(scope.product, &request.symbol)?;
    let id = config.binance_client_order_id("order_1")?;
    request.client_order_id = Some(id.clone());
    let wire = binance::order_wire::serialize_and_verify_new_order(&scope, &symbol, &request, &id)?;
    assert!(wire
        .params
        .contains(&("newClientOrderId".into(), "x-TestBn-order_1".into())));
    Ok(())
}

#[test]
fn explicit_values_win_and_invalid_existing_headers_fail() -> TestResult {
    let config = configured()?
        .with_okx_tag("Custom")?
        .with_bitget_channel("Channel")?
        .with_bybit_referer("Ref")?
        .with_binance_broker_id("Other")?;
    assert_eq!(
        config.resolve_okx_broker_code(None),
        Some(OkxBrokerCode::parse("Custom")?)
    );
    let code = OkxBrokerCode::parse("Existing")?;
    assert_eq!(
        config.resolve_okx_broker_code(Some(code.clone())),
        Some(code)
    );
    assert_eq!(
        config
            .apply_to_bitget(bitget_config())?
            .broker_id
            .as_deref(),
        Some("Channel")
    );
    assert_eq!(
        config.apply_to_bybit(bybit_config())?.referer.as_deref(),
        Some("Ref")
    );
    assert_eq!(config.binance_client_order_id("abc")?, "x-Other-abc");
    assert_eq!(
        config
            .apply_to_bitget(bitget_config().with_broker_id("old"))?
            .broker_id
            .as_deref(),
        Some("old")
    );
    assert_eq!(
        config
            .apply_to_bybit(bybit_config().with_referer("old"))?
            .referer
            .as_deref(),
        Some("old")
    );
    assert!(config
        .apply_to_bitget(bitget_config().with_broker_id("a\nb"))
        .is_err());
    assert!(config
        .apply_to_bybit(bybit_config().with_referer("a\rb"))
        .is_err());
    Ok(())
}

#[test]
fn disabled_and_unset_are_identical() -> TestResult {
    let disabled = configured()?.without_attribution();
    assert_eq!(disabled, BrokerAttribution::from_env_map(|_| None)?);
    assert_eq!(disabled, BrokerAttribution::default());
    assert!(disabled.resolve_okx_broker_code(None).is_none());
    assert!(disabled
        .apply_to_bitget(bitget_config())?
        .broker_id
        .is_none());
    assert!(disabled.apply_to_bybit(bybit_config())?.referer.is_none());
    assert_eq!(disabled.binance_client_order_id("order")?, "order");
    Ok(())
}

#[test]
fn malformed_env_rejects_the_whole_configuration() {
    for (key, limit) in [
        ("CONNECTOR_OKX_BROKER_TAG", 16),
        ("CONNECTOR_BITGET_CHANNEL_CODE", 128),
        ("CONNECTOR_BYBIT_REFERER", 128),
        ("CONNECTOR_BINANCE_BROKER_ID", 32),
    ] {
        for bad in ["", "a\nb", " a", "a\u{7f}", &"x".repeat(limit + 1)] {
            let result = BrokerAttribution::from_env_map(|k| {
                Some(if k == key { bad } else { "ok" }.to_owned())
            });
            assert!(matches!(result, Err(ConnectorError::InvalidConfig { .. })));
        }
    }
    assert!(BrokerAttribution::default().with_okx_tag("bad-").is_err());
}

#[test]
fn binance_boundary_and_retries() -> TestResult {
    let build = binance_attributed_client_order_id;
    let id = build(Some("A"), &"s".repeat(32))?;
    assert_eq!(id.len(), 36);
    assert!(binance_is_valid_client_id(&id));
    assert_eq!(build(Some("A"), &id)?, id);
    assert_eq!(build(Some(&"a".repeat(32)), "z")?.len(), 36);
    for bad in ["", "x-A-", "bad!", "한", &"s".repeat(33)] {
        assert!(build(Some("A"), bad).is_err());
    }
    for bad in ["", "bad-id", "a_b", "한", &"a".repeat(33)] {
        assert!(build(Some(bad), "id").is_err());
    }
    assert!(build(None, "bad!").is_err());
    Ok(())
}

fn address(byte: &str) -> String {
    format!("0x{}", byte.repeat(20))
}

#[test]
fn dex_defaults_stay_off_and_orders_remain_zero_only() {
    let config = DexBuilderFeeConfig::default();
    assert!(config.hyperliquid.is_none() && config.grvt.is_none());
    assert_eq!(GRVT_BUILDER_FEE_STR, "0");
    assert_eq!(GRVT_BUILDER_FEE_UINT32, 0);
    assert!(grvt_require_zero_builder_fee("0").is_ok());
    assert!(grvt_require_zero_builder_fee("0.001").is_err());
}

#[test]
fn dex_rejects_invalid_opt_in() {
    for bad in ["bad", &address("00"), &address("zz")] {
        assert!(hl_builder_config(bad, 1, None).is_err());
        assert!(GrvtBuilderOptIn::new(bad, 1).is_err());
    }
    for fee in [0, 101, u32::MAX] {
        assert!(hl_builder_config(&address("ab"), fee, None).is_err());
        assert!(GrvtBuilderOptIn::new(&address("ab"), fee).is_err());
    }
}

#[test]
fn hyperliquid_approval_tracks_validated_fee_and_evidence() -> TestResult {
    let builder = address("AB");
    let env = HlEnv::Testnet;
    let mut config = hl_builder_config(&builder, 100, None)?;
    assert!(config.validate_for_mode(Mode::Live).is_err());
    assert_eq!(
        hl_builder_approval_json(env, &config, 42)?,
        hl_build_approve_builder_fee_json(env, "0.1%", &address("ab"), 42)?
    );
    config.fee_tenths_bp = 101;
    assert!(hl_builder_approval_json(env, &config, 42).is_err());
    let evidence = HlBuilderApprovalEvidence::new(
        env,
        &address("cd"),
        &builder,
        10,
        UtcInstant::from_unix_timestamp(1_800_000_000)?,
    )?;
    assert!(hl_builder_config(&builder, 11, Some(evidence.clone())).is_err());
    assert!(hl_builder_config(&address("ef"), 1, Some(evidence.clone())).is_err());
    let approved = hl_builder_config(&builder, 10, Some(evidence))?;
    approved.validate_for_mode(Mode::Live)?;
    assert!(hl_builder_approval_json(HlEnv::Mainnet, &approved, 42).is_err());
    Ok(())
}

#[test]
fn grvt_authorization_matches_futures_cap_and_signed_fields() -> TestResult {
    let wallet = address("cd");
    let mut auth = GrvtBuilderAuthorization {
        env: GrvtEnv::Testnet,
        main_account_id: &wallet,
        signer: &wallet,
        signature_hex: &format!("0x{}{}1b", "11".repeat(32), "22".repeat(32)),
        expiration_ns: 1_800_000_000_000_000_000,
        nonce: 7,
    };
    for (fee, rate) in [(1, "0.001"), (10, "0.01"), (100, "0.1")] {
        let config = GrvtBuilderOptIn::new(&address("AB"), fee)?;
        assert_eq!(
            grvt_build_builder_authorize_payload(&config, &auth)?,
            json!({
                "main_account_id":wallet,"builder_account_id":address("ab"),
                "max_futures_fee_rate":rate,"max_spot_fee_rate":"0",
                "signature":{"signer":wallet,"r":format!("0x{}","11".repeat(32)),
                "s":format!("0x{}","22".repeat(32)),"v":27,"expiration":"1800000000000000000","nonce":7,"chain_id":"326"}
            })
        );
    }
    let config = GrvtBuilderOptIn::new(&address("ab"), 10)?;
    auth.signature_hex = "malformed";
    assert!(grvt_build_builder_authorize_payload(&config, &auth).is_err());
    Ok(())
}
