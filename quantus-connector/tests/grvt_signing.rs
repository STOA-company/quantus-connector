use quantus_connector::{
    grvt_add_signer_typed_data, grvt_classify_error, grvt_client_order_id, grvt_is_valid_address,
    grvt_is_valid_sub_account_id, grvt_normalize_address, grvt_order_typed_data,
    grvt_parse_retry_after_secs, grvt_price_int, grvt_require_zero_builder_fee, grvt_scaled_int,
    grvt_split_signature_hex, grvt_validate_origin_host, grvt_validate_path,
    grvt_wallet_login_typed_data, GrvtEip712PrimaryType, GrvtEndpointKind, GrvtEnv, GrvtErrorKind,
    GrvtHttpError, GrvtOrderLegSignInput, GrvtOrderSignInput, GrvtOrderStatus, GrvtRejectReason,
    GrvtSignError, Mode, GRVT_BUILDER_FEE_STR, GRVT_BUILDER_FEE_UINT32, GRVT_DOMAIN_NAME,
    GRVT_DOMAIN_VERSION, GRVT_PERMISSION_TRADE, GRVT_PRICE_MULTIPLIER, GRVT_ZERO_ADDRESS,
    SIGNATURE_MAX_SECS, WALLET_LOGIN_MAX_SECS,
};
use rust_decimal::Decimal;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const SAMPLE_WALLET: &str = "0xAbCdEf0123456789aBcDeF0123456789AbCdEf01";
const SAMPLE_SIGNER: &str = "0x1111111111111111111111111111111111111111";
const SAMPLE_BUILDER: &str = "0x2222222222222222222222222222222222222222";
const SAMPLE_INST_HASH: &str = "0x030501";
const BASE_NOW_NS: i128 = 1_763_769_600_000_000_000;

fn dec(raw: &str) -> Result<Decimal, Box<dyn std::error::Error>> {
    Ok(Decimal::from_str_exact(raw)?)
}

#[test]
fn scaling_vectors_match_python_pysdk_truncation() -> TestResult {
    assert_eq!(GRVT_PRICE_MULTIPLIER, 1_000_000_000);
    assert_eq!(grvt_scaled_int(dec("1.013")?, 9)?, 1_013_000_000);
    assert_eq!(grvt_price_int(dec("68900.5")?)?, 68_900_500_000_000);
    assert_eq!(grvt_scaled_int(dec("1.1231231239")?, 9)?, 1_123_123_123);
    assert_eq!(
        grvt_price_int(dec("68900.7771234799")?)?,
        68_900_777_123_479
    );
    assert_eq!(grvt_scaled_int(dec("0")?, 9)?, 0);
    assert_eq!(
        grvt_scaled_int(dec("-0.001")?, 9),
        Err(GrvtSignError::NegativeValue)
    );
    assert_eq!(
        grvt_price_int(dec("-1")?),
        Err(GrvtSignError::NegativeValue)
    );
    assert_eq!(
        grvt_scaled_int(dec("1")?, 19),
        Err(GrvtSignError::ScaleOverflow)
    );
    assert_eq!(
        grvt_scaled_int(dec("1000000000000000")?, 9),
        Err(GrvtSignError::ScaleOverflow)
    );
    Ok(())
}

fn sample_order_input(
    leg: GrvtOrderLegSignInput,
    builder: Option<&str>,
    builder_fee: Option<&str>,
    tif: &str,
    exp_ns: i64,
) -> GrvtOrderSignInput {
    GrvtOrderSignInput {
        chain_id: GrvtEnv::Testnet.chain_id(),
        sub_account_id: "1234567890".to_owned(),
        is_market: false,
        time_in_force: tif.to_owned(),
        post_only: false,
        reduce_only: false,
        legs: vec![leg],
        builder: builder.map(str::to_owned),
        builder_fee: builder_fee.map(str::to_owned),
        nonce: 42,
        expiration_ns: exp_ns,
    }
}

#[test]
fn zero_builder_fee_lock_and_order_typed_data_schemas() -> TestResult {
    for ok_fee in [GRVT_BUILDER_FEE_STR, "0", "0.0", "0.000000", " 0 "] {
        assert_eq!(grvt_require_zero_builder_fee(ok_fee), Ok(()));
    }
    for bad_fee in ["0.001", "0.0001", "1", "-0.001", "abc", "", "NaN", "1e-6"] {
        assert_eq!(
            grvt_require_zero_builder_fee(bad_fee),
            Err(GrvtSignError::BuilderFeeNonZero)
        );
    }

    let exp_ns = i64::try_from(BASE_NOW_NS + 3_600_000_000_000)?;
    let leg = GrvtOrderLegSignInput {
        instrument_hash: SAMPLE_INST_HASH.to_owned(),
        base_decimals: 9,
        size: dec("1.013")?,
        limit_price: dec("68900.5")?,
        is_buying_asset: true,
    };

    let with_builder = grvt_order_typed_data(&sample_order_input(
        leg.clone(),
        Some(SAMPLE_BUILDER),
        Some("0"),
        "GOOD_TILL_TIME",
        exp_ns,
    ))?;
    assert_eq!(
        with_builder.primary_type,
        GrvtEip712PrimaryType::OrderWithBuilderFee
    );
    assert_eq!(with_builder.domain.name, GRVT_DOMAIN_NAME);
    assert_eq!(with_builder.domain.version, GRVT_DOMAIN_VERSION);
    assert_eq!(with_builder.domain.chain_id, 326);
    assert_eq!(
        with_builder.message_u32("builderFee"),
        Some(GRVT_BUILDER_FEE_UINT32)
    );
    assert_eq!(with_builder.message_str("builder"), Some(SAMPLE_BUILDER));
    assert_eq!(with_builder.message_i64("expiration"), Some(exp_ns));
    let wire_json = with_builder.to_eth_sign_typed_data_v4_json()?;
    let wire_msg = wire_json.get("message").ok_or("missing wire message")?;
    assert!(wire_msg
        .get("expiration")
        .is_some_and(serde_json::Value::is_string));
    assert_eq!(
        wire_msg.get("nonce").and_then(serde_json::Value::as_u64),
        Some(42)
    );

    let nonzero_fee = grvt_order_typed_data(&sample_order_input(
        leg.clone(),
        Some(SAMPLE_BUILDER),
        Some("0.001"),
        "GOOD_TILL_TIME",
        exp_ns,
    ));
    assert_eq!(nonzero_fee, Err(GrvtSignError::BuilderFeeNonZero));

    let untagged = grvt_order_typed_data(&sample_order_input(
        leg,
        Some(GRVT_ZERO_ADDRESS),
        None,
        "IMMEDIATE_OR_CANCEL",
        exp_ns,
    ))?;
    assert_eq!(untagged.primary_type, GrvtEip712PrimaryType::Order);
    assert!(untagged.message.get("builder").is_none());
    assert!(untagged.message.get("builderFee").is_none());
    Ok(())
}

#[test]
fn wallet_login_and_add_signer_typed_data_enforces_bounds_and_trade_only() -> TestResult {
    let ok_login_exp =
        i64::try_from(BASE_NOW_NS + i128::from(WALLET_LOGIN_MAX_SECS) * 1_000_000_000)?;
    let login = grvt_wallet_login_typed_data(SAMPLE_WALLET, 326, 99, ok_login_exp, BASE_NOW_NS)?;
    assert_eq!(login.primary_type, GrvtEip712PrimaryType::WalletLogin);
    assert_eq!(
        login.message_str("signer"),
        Some("0xabcdef0123456789abcdef0123456789abcdef01")
    );
    let login_json = login.to_eth_sign_typed_data_v4_json()?;
    let login_msg = login_json.get("message").ok_or("missing login message")?;
    assert!(login_msg
        .get("expiration")
        .is_some_and(serde_json::Value::is_string));
    assert_eq!(
        login_msg.get("nonce").and_then(serde_json::Value::as_u64),
        Some(99)
    );

    let too_long_login =
        i64::try_from(BASE_NOW_NS + i128::from(WALLET_LOGIN_MAX_SECS + 1) * 1_000_000_000)?;
    assert_eq!(
        grvt_wallet_login_typed_data(SAMPLE_WALLET, 326, 99, too_long_login, BASE_NOW_NS),
        Err(GrvtSignError::InvalidExpiration)
    );

    let ok_auth_exp =
        i64::try_from(BASE_NOW_NS + i128::from(SIGNATURE_MAX_SECS - 60) * 1_000_000_000)?;
    let auth = grvt_add_signer_typed_data(
        SAMPLE_WALLET,
        SAMPLE_SIGNER,
        SAMPLE_BUILDER,
        326,
        1234,
        ok_auth_exp,
        BASE_NOW_NS,
    )?;
    assert_eq!(
        auth.primary_type,
        GrvtEip712PrimaryType::AddAccountSignerWithBuilder
    );
    assert_eq!(auth.message_str("permissions"), Some(GRVT_PERMISSION_TRADE));
    assert_eq!(auth.message_u32("maxFutureFeeRate"), Some(0));
    assert_eq!(auth.message_u32("maxSpotFeeRate"), Some(0));
    let auth_json = auth.to_eth_sign_typed_data_v4_json()?;
    let auth_msg = auth_json.get("message").ok_or("missing auth message")?;
    assert!(auth_msg
        .get("expiration")
        .is_some_and(serde_json::Value::is_string));
    assert_eq!(
        auth_msg.get("nonce").and_then(serde_json::Value::as_u64),
        Some(1234)
    );

    let too_long_auth =
        i64::try_from(BASE_NOW_NS + i128::from(SIGNATURE_MAX_SECS + 1) * 1_000_000_000)?;
    assert_eq!(
        grvt_add_signer_typed_data(
            SAMPLE_WALLET,
            SAMPLE_SIGNER,
            SAMPLE_BUILDER,
            326,
            1234,
            too_long_auth,
            BASE_NOW_NS,
        ),
        Err(GrvtSignError::InvalidExpiration)
    );
    Ok(())
}

#[test]
fn client_order_id_matches_python_adapter_exact_vectors() -> TestResult {
    let vectors = [
        ("intent-1", "12849124598342353211"),
        ("intent-1:tp", "16212279385599542896"),
        ("intent-1:sl", "15938506535986253740"),
        ("order-abc-123", "16532252990231140529"),
        ("", "16406829232824261652"),
    ];
    for (key, expected) in vectors {
        let got = grvt_client_order_id(key);
        assert_eq!(got, expected);
        let parsed = got.parse::<u64>()?;
        assert!(parsed >= (1_u64 << 63));
    }
    Ok(())
}

#[test]
fn signature_split_address_and_sub_account_validation() -> TestResult {
    let r = "11".repeat(32);
    let s = "22".repeat(32);
    let sig_v0 = grvt_split_signature_hex(&format!("0x{r}{s}00"))?;
    assert_eq!(sig_v0.v, 27);
    assert_eq!(sig_v0.r, format!("0x{r}"));
    assert_eq!(sig_v0.s, format!("0x{s}"));

    let sig_v1 = grvt_split_signature_hex(&format!("{r}{s}01"))?;
    assert_eq!(sig_v1.v, 28);
    assert_eq!(
        grvt_split_signature_hex(&format!("0x{r}{s}1d")),
        Err(GrvtSignError::InvalidSignatureV)
    );
    assert_eq!(
        grvt_split_signature_hex("0xdeadbeef"),
        Err(GrvtSignError::InvalidSignatureFormat)
    );

    assert!(grvt_is_valid_address(SAMPLE_WALLET));
    assert!(!grvt_is_valid_address(
        "abcdef0123456789abcdef0123456789abcdef01"
    ));
    assert!(!grvt_is_valid_address("0x1234"));
    assert_eq!(
        grvt_normalize_address(SAMPLE_WALLET).as_deref(),
        Some("0xabcdef0123456789abcdef0123456789abcdef01")
    );
    assert!(grvt_is_valid_sub_account_id("1234567890"));
    assert!(!grvt_is_valid_sub_account_id(""));
    assert!(!grvt_is_valid_sub_account_id("123abc"));
    Ok(())
}

#[test]
fn env_matrix_and_http_allowlist_block_money_movement_and_cross_env() {
    assert_eq!(GrvtEnv::Testnet.chain_id(), 326);
    assert_eq!(GrvtEnv::Prod.chain_id(), 325);
    assert_eq!(
        GrvtEnv::Testnet.edge_origin(),
        "https://edge.testnet.grvt.io"
    );
    assert_eq!(
        GrvtEnv::Testnet.trades_origin(),
        "https://trades.testnet.grvt.io"
    );
    assert_eq!(
        GrvtEnv::Testnet.market_data_origin(),
        "https://market-data.testnet.grvt.io"
    );
    assert_eq!(GrvtEnv::Prod.edge_origin(), "https://edge.grvt.io");
    assert_eq!(GrvtEnv::Prod.trades_origin(), "https://trades.grvt.io");
    assert_eq!(
        GrvtEnv::Prod.market_data_origin(),
        "https://market-data.grvt.io"
    );
    assert_eq!(
        GrvtEnv::from_non_live_mode(Mode::Live),
        Err("grvt_live_mode_forbidden")
    );
    assert_eq!(
        GrvtEnv::from_non_live_mode(Mode::Demo),
        Ok(GrvtEnv::Testnet)
    );

    assert_eq!(
        grvt_validate_path("/auth/builder/authorize"),
        Ok(GrvtEndpointKind::Edge)
    );
    assert_eq!(
        grvt_validate_path("/full/v2/bulk_orders"),
        Ok(GrvtEndpointKind::Trades)
    );
    assert_eq!(
        grvt_validate_path("/full/v1/ticker"),
        Ok(GrvtEndpointKind::MarketData)
    );

    for forbidden in [
        "/full/v1/withdrawal",
        "/full/v1/transfer",
        "/full/v1/vault_invest",
        "/full/v1/set_derisk_mm_ratio",
        "/full/v1/deposit",
        "/full/v1/bridge",
        "/FULL/V1/WITHDRAWAL",
        "/full/v1/not_in_allowlist",
    ] {
        assert_eq!(
            grvt_validate_path(forbidden),
            Err(GrvtHttpError::ForbiddenPath)
        );
    }

    assert_eq!(
        grvt_validate_origin_host(GrvtEnv::Testnet, "https://trades.testnet.grvt.io"),
        Ok(())
    );
    assert_eq!(
        grvt_validate_origin_host(GrvtEnv::Testnet, "https://trades.grvt.io"),
        Err(GrvtHttpError::ForbiddenHost)
    );
    assert_eq!(
        grvt_validate_origin_host(GrvtEnv::Prod, "https://trades.testnet.grvt.io"),
        Err(GrvtHttpError::ForbiddenHost)
    );
    assert_eq!(
        grvt_validate_origin_host(GrvtEnv::Testnet, "http://trades.testnet.grvt.io"),
        Err(GrvtHttpError::ForbiddenHost)
    );
}

#[test]
fn error_classification_status_and_reject_reason_allowlists() {
    for ambiguous_code in [1002, 1005, 2012, 2084, 9999] {
        let err = grvt_classify_error(Some(400), Some(ambiguous_code), None);
        assert_eq!(err.kind, GrvtErrorKind::Unknown);
        assert!(!err.is_definite_reject());
    }
    let server_500 = grvt_classify_error(Some(500), Some(2001), None);
    assert_eq!(server_500.kind, GrvtErrorKind::Unknown);

    let open_limit = grvt_classify_error(Some(400), Some(2090), Some("17"));
    assert_eq!(open_limit.kind, GrvtErrorKind::OpenOrdersLimit);
    assert!(open_limit.is_definite_reject());

    let restricted = grvt_classify_error(Some(403), Some(2091), None);
    assert_eq!(restricted.kind, GrvtErrorKind::AccountRestricted);

    let rate_custom = grvt_classify_error(Some(429), Some(1006), Some("17"));
    assert_eq!(
        rate_custom.kind,
        GrvtErrorKind::RateLimited {
            retry_after_secs: 17
        }
    );
    assert_eq!(grvt_parse_retry_after_secs(None), 30);
    assert_eq!(grvt_parse_retry_after_secs(Some("bogus")), 30);
    assert_eq!(grvt_parse_retry_after_secs(Some("-5")), 30);
    assert_eq!(grvt_parse_retry_after_secs(Some("9999")), 600);

    let auth_401 = grvt_classify_error(Some(401), Some(1000), None);
    assert!(auth_401.is_recoverable_session_401());
    let ip_reject_401 = grvt_classify_error(Some(401), Some(1008), None);
    assert_eq!(ip_reject_401.kind, GrvtErrorKind::Auth);
    assert!(!ip_reject_401.is_recoverable_session_401());

    let not_found = grvt_classify_error(Some(404), Some(1004), None);
    assert!(not_found.is_not_found_1004());

    assert_eq!(
        grvt_classify_error(Some(400), Some(2080), None).kind,
        GrvtErrorKind::InsufficientFunds
    );
    assert_eq!(
        grvt_classify_error(Some(400), Some(2060), None).kind,
        GrvtErrorKind::SymbolNotFound
    );
    assert_eq!(
        grvt_classify_error(Some(400), Some(2101), None).kind,
        GrvtErrorKind::NotSupported
    );
    assert_eq!(
        grvt_classify_error(Some(400), Some(2235), None).kind,
        GrvtErrorKind::InvalidOrder
    );

    assert_eq!(
        GrvtOrderStatus::parse_allowlisted(Some("FILLED")),
        Some(GrvtOrderStatus::Filled)
    );
    assert_eq!(
        GrvtOrderStatus::parse_allowlisted(Some("MYSTERY")),
        Some(GrvtOrderStatus::Unrecognized)
    );
    assert_eq!(GrvtOrderStatus::parse_allowlisted(Some("")), None);

    let overlap = GrvtRejectReason::parse_allowlisted(Some("OVERLAPPING_CLIENT_ORDER_ID"));
    assert_eq!(overlap, Some(GrvtRejectReason::OverlappingClientOrderId));
    assert!(overlap.is_some_and(GrvtRejectReason::is_inconclusive_unknown));
    let margin = GrvtRejectReason::parse_allowlisted(Some("BELOW_MARGIN"));
    assert_eq!(margin, Some(GrvtRejectReason::BelowMargin));
    assert!(!margin.is_some_and(GrvtRejectReason::is_inconclusive_unknown));
    assert!(margin.is_some_and(GrvtRejectReason::is_funds_related));
    assert_eq!(
        GrvtRejectReason::parse_allowlisted(Some("SOMETHING_NEW")),
        Some(GrvtRejectReason::Unrecognized)
    );
}
