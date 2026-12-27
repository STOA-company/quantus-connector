//! Unit tests proving fail-closed behavior for Hyperliquid env, feature flags, builder, and HTTP guards.
use qb_types::time::UtcInstant;
use serde_json::json;
use time::OffsetDateTime;

use crate::{
    adapters::hyperliquid::{
        env::{
            hl_normalize_address, hl_normalize_cloid, hl_normalize_coin, hl_parse_bool_flag,
            HlBuilderApprovalEvidence, HlBuilderConfig, HlConfig, HlEnv, HlFeatureGate,
            HL_MAX_PERP_BUILDER_FEE_TENTHS_BP,
        },
        errors::HlErrorKind,
        http::{
            guard_exchange_action, hl_guard_l1_action, validate_hl_path, HlHttpClient,
            HL_ALLOWED_PATHS, HL_FORBIDDEN_EXCHANGE_ACTIONS,
        },
        read::{validate_hl_read_scope, HlAdapter},
    },
    core::{ConnectorError, Market, Mode, Product, Scope, Venue},
};

const BUILDER_ADDR: &str = "0x2222222222222222222222222222222222222222";
const USER_ADDR: &str = "0x3333333333333333333333333333333333333333";

fn ev(env: HlEnv, max_fee: u32) -> Result<HlBuilderApprovalEvidence, Box<dyn std::error::Error>> {
    let ts = UtcInstant::from_offset(OffsetDateTime::from_unix_timestamp(1_763_769_600)?)?;
    Ok(HlBuilderApprovalEvidence::new(
        env,
        USER_ADDR,
        BUILDER_ADDR,
        max_fee,
        ts,
    )?)
}

fn scope(mode: Mode) -> Scope {
    Scope {
        venue: Venue::Hyperliquid,
        account_ref: "acct-hl-01".to_owned(),
        market: Market::Crypto,
        product: Product::Linear,
        mode,
        request_id: "req-hl-guard-1".to_owned(),
    }
}

#[test]
fn feature_gate_defaults_fail_closed() {
    let gate = HlFeatureGate::default();
    assert!(!gate.hl_adapter_enabled);
    assert!(!gate.allow_real_orders);
    assert!(!gate.allow_mainnet_live);
    assert_eq!(gate, HlFeatureGate::disabled());
    assert_eq!(HlConfig::new(HlEnv::Mainnet).feature_gate, gate);

    assert_eq!(
        gate.check_read_allowed(HlEnv::Testnet, Mode::Demo)
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::FeatureDisabled)
    );
    assert_eq!(
        gate.check_write_allowed(HlEnv::Testnet, Mode::Demo, None)
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::FeatureDisabled)
    );
    assert_eq!(
        HlFeatureGate::read_only_enabled()
            .check_write_allowed(HlEnv::Testnet, Mode::Demo, None)
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::LiveModeForbidden)
    );
}

#[test]
fn bool_flag_parser_accepts_only_true() {
    assert!(hl_parse_bool_flag(Some("true")));
    assert!(hl_parse_bool_flag(Some(" TRUE ")));
    assert!(!hl_parse_bool_flag(None));
    assert!(!hl_parse_bool_flag(Some("")));
    assert!(!hl_parse_bool_flag(Some("false")));
    assert!(!hl_parse_bool_flag(Some("1")));
    assert!(!hl_parse_bool_flag(Some("yes")));
}

#[test]
fn mainnet_live_write_requires_explicit_opt_in_and_approved_builder(
) -> Result<(), Box<dyn std::error::Error>> {
    let builder_unapproved = HlBuilderConfig::new(BUILDER_ADDR, 10)?;
    assert_eq!(builder_unapproved.max_fee_rate_percent_str(), "0.01%");
    let builder_approved = builder_unapproved
        .clone()
        .with_approval_evidence(ev(HlEnv::Mainnet, 10)?)?;

    let gate_no_mainnet = HlFeatureGate::disabled()
        .with_adapter_enabled(true)
        .with_allow_real_orders(true);
    assert_eq!(
        gate_no_mainnet
            .check_write_allowed(HlEnv::Mainnet, Mode::Live, Some(&builder_approved))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::LiveModeForbidden)
    );

    let gate_mainnet = gate_no_mainnet.with_allow_mainnet_live(true);
    assert_eq!(
        gate_mainnet
            .check_write_allowed(HlEnv::Mainnet, Mode::Live, None)
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::BuilderNotConfigured)
    );
    // live positive fee without verified maxBuilderFee approval evidence fails closed
    assert_eq!(
        gate_mainnet
            .check_write_allowed(HlEnv::Mainnet, Mode::Live, Some(&builder_unapproved))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::BuilderNotConfigured)
    );
    assert_eq!(
        gate_mainnet
            .check_write_allowed(HlEnv::Mainnet, Mode::Demo, Some(&builder_approved))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::LiveModeForbidden)
    );
    assert_eq!(
        gate_mainnet
            .check_write_allowed(HlEnv::Testnet, Mode::Live, Some(&builder_approved))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::LiveModeForbidden)
    );
    assert!(gate_mainnet
        .check_write_allowed(HlEnv::Mainnet, Mode::Live, Some(&builder_approved))
        .is_ok());
    Ok(())
}

#[test]
fn builder_config_rejects_zero_address_and_excess_fees() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        HlBuilderConfig::new("0x0000000000000000000000000000000000000000", 10)
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::BuilderNotConfigured)
    );
    assert_eq!(
        HlBuilderConfig::new(BUILDER_ADDR, HL_MAX_PERP_BUILDER_FEE_TENTHS_BP + 1)
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::BuilderNotConfigured)
    );
    let cfg = HlBuilderConfig::new(BUILDER_ADDR, 15)?;
    assert_eq!(
        cfg.with_approval_evidence(ev(HlEnv::Mainnet, 10)?)
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::BuilderNotConfigured)
    );
    Ok(())
}

#[test]
fn http_strict_allowlist_blocks_all_forbidden_unknown_and_nested_actions() {
    assert!(validate_hl_path("/info").is_ok());
    assert!(validate_hl_path("/exchange").is_ok());
    // Money-movement and near-miss paths are unreachable.
    for path in ["/withdraw", "/info/", "/exchange/", ""] {
        assert_eq!(
            validate_hl_path(path).err().map(|e| e.kind),
            Some(HlErrorKind::ForbiddenPath),
            "expected path {path:?} to be rejected"
        );
    }
    assert_eq!(HL_ALLOWED_PATHS, ["/info", "/exchange"]);

    // Every forbidden custody / transfer / multiSig action rejected
    for action in HL_FORBIDDEN_EXCHANGE_ACTIONS {
        assert_eq!(
            hl_guard_l1_action(&json!({ "type": action }))
                .err()
                .map(|e| e.kind),
            Some(HlErrorKind::ForbiddenAction),
            "expected {action} to be rejected"
        );
    }
    // Unknown outer action rejected (allowlist, not just denylist!)
    assert_eq!(
        hl_guard_l1_action(&json!({ "type": "unknownCustomAction" }))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::ForbiddenAction)
    );
    // multiSig wrapping a transfer rejected
    assert_eq!(
        hl_guard_l1_action(&json!({
            "type": "multiSig",
            "payload": { "action": { "type": "usdSend", "amount": "10" } }
        }))
        .err()
        .map(|e| e.kind),
        Some(HlErrorKind::ForbiddenAction)
    );
    // Nested action inside order rejected
    assert_eq!(
        hl_guard_l1_action(&json!({
            "type": "order",
            "orders": [{ "action": { "type": "withdraw3" } }],
            "grouping": "na"
        }))
        .err()
        .map(|e| e.kind),
        Some(HlErrorKind::ForbiddenAction)
    );
    // Approvals cannot pass through the trading-action guard
    assert_eq!(
        hl_guard_l1_action(&json!({ "type": "approveAgent" }))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::ForbiddenAction)
    );
}

#[test]
fn l1_action_guard_rejects_outer_signer_and_missing_type_and_permits_trading_actions() {
    // Mixed-case outerSigner key is rejected
    assert_eq!(
        hl_guard_l1_action(&json!({ "type": "order", "outerSigner": USER_ADDR }))
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::ForbiddenAction)
    );
    // Non-object action and missing type fail closed
    assert!(hl_guard_l1_action(&json!("order")).is_err());
    assert!(hl_guard_l1_action(&json!({ "orders": [] })).is_err());
    // Strict allowlist permits order, cancel, cancelByCloid
    for ok_ty in ["order", "cancel", "cancelByCloid"] {
        assert!(hl_guard_l1_action(&json!({ "type": ok_ty })).is_ok());
    }
}

#[test]
fn http_override_blocks_external_hosts_when_unapproved_and_non_standard_ports() {
    // External host rejected when allow_external_host == false (both without and with override!)
    assert!(HlHttpClient::new(HlEnv::Testnet, None, false).is_err());
    assert!(HlHttpClient::new(
        HlEnv::Testnet,
        Some("https://api.hyperliquid-testnet.xyz"),
        false
    )
    .is_err());
    assert!(HlHttpClient::new(HlEnv::Mainnet, Some("https://api.hyperliquid.xyz"), false).is_err());
    // Non-standard port on official host rejected even when allow_external_host == true!
    assert!(HlHttpClient::new(
        HlEnv::Testnet,
        Some("https://api.hyperliquid-testnet.xyz:8443"),
        true
    )
    .is_err());
    assert!(HlHttpClient::new(
        HlEnv::Mainnet,
        Some("https://api.hyperliquid.xyz:8443"),
        true
    )
    .is_err());
    // Wrong env official host and spoofed host rejected
    assert!(HlHttpClient::new(HlEnv::Testnet, Some("https://api.hyperliquid.xyz"), true).is_err());
    assert!(HlHttpClient::new(HlEnv::Testnet, Some("https://evil.example.com"), true).is_err());
    // Loopback allowed for offline mocks regardless of allow_external_host
    let loopback =
        qb_http_client::loopback_origin(std::net::SocketAddr::from(([127, 0, 0, 1], 18080)));
    assert!(loopback.is_ok());
    if let Ok(origin) = loopback {
        assert!(HlHttpClient::new(HlEnv::Testnet, Some(&origin), false).is_ok());
    }
    // Exact official HTTPS origin allowed ONLY when allow_external_host == true
    assert!(HlHttpClient::new(
        HlEnv::Testnet,
        Some("https://api.hyperliquid-testnet.xyz"),
        true
    )
    .is_ok());
    assert!(HlHttpClient::new(HlEnv::Testnet, None, true).is_ok());
    // HlAdapter::new enforces the same rule
    assert!(HlAdapter::new(
        HlConfig::new(HlEnv::Testnet)
            .with_adapter_enabled(true)
            .with_base_url_override("https://api.hyperliquid-testnet.xyz")
    )
    .is_err());
}

#[test]
fn normalizers_and_read_scope_enforce_strict_invariants() -> Result<(), Box<dyn std::error::Error>>
{
    assert_eq!(
        hl_normalize_address("0xAbCdEf0123456789AbCdEf0123456789AbCdEf01")?,
        "0xabcdef0123456789abcdef0123456789abcdef01"
    );
    assert!(hl_normalize_address("0x1234").is_err());
    assert_eq!(
        hl_normalize_cloid("0x00112233445566778899AABBCCDDEEFF")?,
        "0x00112233445566778899aabbccddeeff"
    );
    assert!(hl_normalize_cloid("0x1234").is_err());
    assert_eq!(hl_normalize_coin("btc-perp")?, "BTC");
    assert_eq!(hl_normalize_coin("ETHUSDT")?, "ETH");

    let loopback =
        qb_http_client::loopback_origin(std::net::SocketAddr::from(([127, 0, 0, 1], 18080)))
            .map_err(|_| "loopback_origin_failed")?;
    let cfg = HlConfig::new(HlEnv::Testnet).with_base_url_override(loopback);
    let _adapter = HlAdapter::new(cfg)?;
    let err = validate_hl_read_scope(
        &scope(Mode::Demo),
        HlEnv::Testnet,
        HlFeatureGate::disabled(),
    );
    assert!(matches!(err, Err(ConnectorError::Unsupported { .. })));
    Ok(())
}

#[test]
fn exchange_envelope_guard_checks_every_field_and_still_bans_custody_actions() {
    let sig = json!({ "r": "0x1", "s": "0x2", "v": 27 });
    for ty in ["order", "cancel", "cancelByCloid"] {
        let body = json!({ "action": { "type": ty }, "nonce": 1, "signature": sig });
        assert!(guard_exchange_action(&body).is_ok(), "{ty}");
    }
    for ty in HL_FORBIDDEN_EXCHANGE_ACTIONS {
        let body = json!({ "action": { "type": ty }, "nonce": 1, "signature": sig });
        assert_eq!(
            guard_exchange_action(&body).err().map(|e| e.kind),
            Some(HlErrorKind::ForbiddenAction),
            "{ty}"
        );
    }
    let order = json!({ "type": "order" });
    for bad in [
        json!({ "action": order, "nonce": 0, "signature": sig }),
        json!({ "action": order, "nonce": 1 }),
        json!({ "action": order, "nonce": 1, "signature": { "r": "0x1", "s": "0x2", "v": 29 } }),
        json!({ "action": order, "nonce": 1, "signature": { "r": "0x1", "s": "0x2", "v": 27, "extra": "bad" } }),
        json!({ "action": order, "nonce": 1, "signature": sig, "expiresAfter": 0 }),
        json!({ "action": order, "nonce": 1, "signature": sig, "vaultAddress": 7 }),
        json!({ "action": order, "nonce": 1, "signature": sig, "multiSigUser": USER_ADDR }),
        json!({ "action": { "type": "order", "outerSigner": USER_ADDR }, "nonce": 1, "signature": sig }),
    ] {
        assert!(guard_exchange_action(&bad).is_err(), "{bad}");
    }
}
