//! Pure contract-parity tests for KRW trading rules (zero network).
use quantus_connector::{
    bithumb_krw_tick_ladder, build_bithumb_jwt, build_upbit_jwt, format_iso_utc_from_ms,
    format_naive_kst_from_ms, is_allowed_krw_mock_origin, is_approved_krw_external_read_origin,
    is_valid_bithumb_client_order_id, is_valid_korbit_client_order_id, is_valid_upbit_identifier,
    parse_canonical_spot_symbol, parse_iso_to_unix_ms, parse_korbit_native_symbol,
    parse_krw_v1_native_symbol, parse_strict_krw_json, parse_wire_decimal, sha512_hex,
    sign_korbit_params, unpublished_krw_limit_qty_step, upbit_krw_tick_ladder, url_encode_params,
    BithumbConfig, BithumbOrderClient, BithumbReadClient, JwtAlg, KorbitConfig, KorbitOrderClient,
    KorbitReadClient, KrwJson, KrwTickLadder, KrwVenue, TickLadderValidationError, UpbitConfig,
    UpbitOrderClient, UpbitReadClient, KRW_COIN_LIMIT_ONLY_REASON, KRW_LIMIT_QTY_STEP_UNPUBLISHED,
    KRW_MARKETS_TTL_SECS,
};
use rust_decimal::Decimal;

use crate::server::{test_creds, TEST_KEY, TEST_SECRET};

fn dec(s: &str) -> Result<Decimal, Box<dyn std::error::Error>> {
    parse_wire_decimal(s).ok_or_else(|| format!("bad decimal {s}").into())
}

#[test]
fn upbit_krw_tick_ladder_matches_boundaries() -> Result<(), Box<dyn std::error::Error>> {
    let ladder = upbit_krw_tick_ladder()?;
    let cases = [
        ("0.00000001", "0.00000001"),
        ("0.00000999", "0.00000001"),
        ("0.00001", "0.0000001"),
        ("0.0001", "0.000001"),
        ("0.001", "0.00001"),
        ("0.01", "0.0001"),
        ("0.1", "0.001"),
        ("0.999", "0.001"),
        ("1", "0.01"),
        ("9.99", "0.01"),
        ("10", "0.1"),
        ("99.9", "0.1"),
        ("100", "1"),
        ("999", "1"),
        ("1000", "1"),
        ("4999", "1"),
        ("5000", "5"),
        ("9995", "5"),
        ("10000", "10"),
        ("49990", "10"),
        ("50000", "50"),
        ("99950", "50"),
        ("100000", "100"),
        ("499900", "100"),
        ("500000", "500"),
        ("999500", "500"),
        ("1000000", "1000"),
        ("2000000", "1000"),
        ("143251000", "1000"),
    ];
    for (price, expected) in cases {
        assert_eq!(
            ladder.tick_at(dec(price)?),
            Some(dec(expected)?),
            "price={price}"
        );
    }
    assert_eq!(ladder.tick_at(dec("0")?), None);
    assert_eq!(ladder.tick_at(dec("-1")?), None);
    assert!(ladder.is_aligned(dec("143251000")?));
    assert!(!ladder.is_aligned(dec("143251500")?));
    assert_eq!(
        ladder.round_down(dec("143251999")?),
        Some(dec("143251000")?)
    );
    assert_eq!(ladder.round_up(dec("143251001")?), Some(dec("143252000")?));
    assert_eq!(ladder.round_up(dec("4999.5")?), Some(dec("5000")?));
    Ok(())
}

#[test]
fn bithumb_krw_tick_ladder_distinct_from_upbit() -> Result<(), Box<dyn std::error::Error>> {
    let upbit = upbit_krw_tick_ladder()?;
    let bithumb = bithumb_krw_tick_ladder()?;
    assert_ne!(upbit, bithumb);
    assert_eq!(bithumb.tick_at(dec("0.5")?), Some(dec("0.0001")?));
    assert_eq!(bithumb.tick_at(dec("1")?), Some(dec("0.001")?));
    assert_eq!(bithumb.tick_at(dec("10")?), Some(dec("0.01")?));
    assert_eq!(bithumb.tick_at(dec("100")?), Some(dec("1")?));
    assert_eq!(bithumb.tick_at(dec("5000")?), Some(dec("5")?));
    assert_eq!(bithumb.tick_at(dec("1000000")?), Some(dec("1000")?));
    // Upbit at 10 KRW is 0.1, whereas Bithumb at 10 KRW is 0.01
    assert_eq!(upbit.tick_at(dec("10")?), Some(dec("0.1")?));
    Ok(())
}

#[test]
fn tick_ladder_validation_and_cross_tier_rounding() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        KrwTickLadder::from_tiers(vec![]),
        Err(TickLadderValidationError::Empty)
    );
    assert_eq!(
        KrwTickLadder::from_str_pairs(&[("-1", "1")]),
        Err(TickLadderValidationError::NegativeFloor)
    );
    assert_eq!(
        KrwTickLadder::from_str_pairs(&[("0", "0")]),
        Err(TickLadderValidationError::NonPositiveTick)
    );
    assert_eq!(
        KrwTickLadder::from_str_pairs(&[("0", "1"), ("0", "2")]),
        Err(TickLadderValidationError::DuplicateFloor)
    );
    // Unsorted tiers sort ascending; price below first floor -> None
    let ladder = KrwTickLadder::from_str_pairs(&[("100", "5"), ("10", "3")])?;
    assert_eq!(ladder.tick_at(dec("9.99")?), None);
    // 99.1 ceiled by tick 3 = 102 -> crosses into floor 100 (tick 5) -> re-aligned to 105!
    let rounded = ladder.round_up(dec("99.1")?);
    assert_eq!(rounded, Some(dec("105")?));
    assert!(ladder.is_aligned(dec("105")?));
    Ok(())
}

#[test]
fn confirmed_krw_constants_and_unpublished_qty_step() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(KRW_COIN_LIMIT_ONLY_REASON, "krw_coin_limit_only");
    assert_eq!(KRW_LIMIT_QTY_STEP_UNPUBLISHED, "0.00000001");
    assert_eq!(KRW_MARKETS_TTL_SECS, 60);
    assert_eq!(
        unpublished_krw_limit_qty_step(KrwVenue::Upbit),
        Some(dec("0.00000001")?)
    );
    assert_eq!(
        unpublished_krw_limit_qty_step(KrwVenue::Korbit),
        Some(dec("0.00000001")?)
    );
    // Bithumb publishes order_quantity step directly, so fallback is None
    assert_eq!(unpublished_krw_limit_qty_step(KrwVenue::Bithumb), None);
    Ok(())
}

#[test]
fn idempotency_key_validators_match_reference() {
    let s64 = "x".repeat(64);
    let s65 = "x".repeat(65);
    let s36 = "a".repeat(36);
    let s37 = "a".repeat(37);
    assert!(is_valid_upbit_identifier("A-b_9.x"));
    assert!(is_valid_upbit_identifier(&s64));
    assert!(!is_valid_upbit_identifier(""));
    assert!(!is_valid_upbit_identifier(&s65));
    assert!(!is_valid_upbit_identifier("has space"));
    assert!(!is_valid_upbit_identifier("a:b"));
    assert!(!is_valid_upbit_identifier("a/b"));
    assert!(!is_valid_upbit_identifier("한글"));

    assert!(is_valid_bithumb_client_order_id("A-b_9"));
    assert!(is_valid_bithumb_client_order_id(&s36));
    assert!(!is_valid_bithumb_client_order_id(""));
    assert!(!is_valid_bithumb_client_order_id(&s37));
    assert!(!is_valid_bithumb_client_order_id("has.dot"));
    assert!(!is_valid_bithumb_client_order_id("has:colon"));

    assert!(is_valid_korbit_client_order_id("qtx-0123456789.:_-AB"));
    assert!(is_valid_korbit_client_order_id(&s36));
    assert!(!is_valid_korbit_client_order_id(""));
    assert!(!is_valid_korbit_client_order_id(&s37));
    assert!(!is_valid_korbit_client_order_id("slash/no"));
    assert!(!is_valid_korbit_client_order_id("한글"));
}

#[test]
fn symbol_roundtrips_and_time_formatters() -> Result<(), Box<dyn std::error::Error>> {
    let sym = parse_canonical_spot_symbol("BTC/KRW")?;
    assert_eq!(sym.to_krw_v1_native(), "KRW-BTC");
    assert_eq!(sym.to_korbit_native(), "btc_krw");
    assert_eq!(parse_krw_v1_native_symbol("KRW-ETH")?.canonical, "ETH/KRW");
    assert_eq!(parse_korbit_native_symbol("xrp_krw")?.canonical, "XRP/KRW");
    assert!(parse_canonical_spot_symbol("BTCKRW").is_err());

    // 2026-08-24T15:00:00Z == 2026-08-25T00:00:00 KST
    let ms = parse_iso_to_unix_ms("2026-08-24T15:00:00Z").ok_or("parse_iso failed")?;
    assert_eq!(
        format_iso_utc_from_ms(ms).as_deref(),
        Some("2026-08-24T15:00:00Z")
    );
    assert_eq!(
        format_naive_kst_from_ms(ms).as_deref(),
        Some("2026-08-25T00:00:00")
    );
    assert_eq!(parse_iso_to_unix_ms("2026-08-25T00:00:00+09:00"), Some(ms));
    assert_eq!(parse_iso_to_unix_ms("2026-08-24T15:00:00"), Some(ms));
    assert_eq!(
        parse_iso_to_unix_ms("2026-08-24T15:00:00.250Z"),
        Some(ms + 250)
    );
    Ok(())
}

#[test]
fn jwt_and_korbit_signing_parity_and_redaction() -> Result<(), Box<dyn std::error::Error>> {
    let creds = test_creds();
    let dbg = format!("{creds:?}");
    assert!(!dbg.contains(TEST_KEY));
    assert!(!dbg.contains(TEST_SECRET));
    assert!(dbg.contains("[REDACTED]"));

    let up_hs256 = build_upbit_jwt(&creds, JwtAlg::Hs256, "n1", &[("uuid", "u-1")])?;
    assert_eq!(up_hs256.split('.').count(), 3);
    let up_hs512 = build_upbit_jwt(&creds, JwtAlg::Hs512, "n1", &[("uuid", "u-1")])?;
    assert_eq!(up_hs512.split('.').count(), 3);
    assert_ne!(up_hs256, up_hs512);

    let bt_jwt = build_bithumb_jwt(&creds, JwtAlg::Hs256, "n2", 1_788_064_000_000, &[])?;
    assert_eq!(bt_jwt.split('.').count(), 3);
    assert_eq!(
        url_encode_params(&[("clientOrderId", "qtx:1.2_3-a")]),
        "clientOrderId=qtx%3A1.2_3-a"
    );
    assert_eq!(sha512_hex("uuid=u-1").len(), 128);
    let korbit_qs = sign_korbit_params(TEST_SECRET, &[("symbol", "btc_krw")], 1_719_232_467_910)?;
    assert!(korbit_qs.starts_with("symbol=btc_krw&timestamp=1719232467910&signature="));
    Ok(())
}

#[test]
fn strict_json_rejects_duplicates_and_keeps_exact_scientific_decimals(
) -> Result<(), Box<dyn std::error::Error>> {
    assert!(parse_strict_krw_json(br#"{"a":1,"a":2}"#).is_err());
    assert!(parse_strict_krw_json(br#"{"outer":{"k":1,"k":2}}"#).is_err());
    assert!(parse_strict_krw_json(br#"{"a":1} trailing"#).is_err());
    let parsed = parse_strict_krw_json(br#"{"px":108580000.0,"vol":9e-05,"id":200}"#)?;
    assert_eq!(
        parsed.get("px").and_then(KrwJson::as_decimal),
        Some(dec("108580000")?)
    );
    assert_eq!(
        parsed.get("vol").and_then(KrwJson::as_decimal),
        Some(dec("0.00009")?)
    );
    assert_eq!(
        parsed.get("id").and_then(KrwJson::as_scalar_str),
        Some("200")
    );
    Ok(())
}

#[test]
fn prod_write_guard_and_host_allowlist_fail_closed() {
    assert!(is_allowed_krw_mock_origin("http://127.0.0.1:8080"));
    assert!(is_allowed_krw_mock_origin("http://localhost:9000"));
    assert!(is_allowed_krw_mock_origin("http://[::1]:9000"));
    assert!(is_allowed_krw_mock_origin("https://upbit.mock.invalid"));
    assert!(is_allowed_krw_mock_origin("https://krw.mock.invalid:8443"));
    assert!(!is_allowed_krw_mock_origin("https://api.upbit.com"));
    assert!(!is_allowed_krw_mock_origin("https://api.bithumb.com"));
    assert!(!is_allowed_krw_mock_origin("https://api.korbit.co.kr"));
    assert!(!is_allowed_krw_mock_origin("https://evil.example.com"));

    assert!(is_approved_krw_external_read_origin(
        KrwVenue::Upbit,
        "https://api.upbit.com"
    ));
    assert!(!is_approved_krw_external_read_origin(
        KrwVenue::Upbit,
        "http://api.upbit.com"
    ));
    assert!(!is_approved_krw_external_read_origin(
        KrwVenue::Upbit,
        "https://api.bithumb.com"
    ));

    // Read clients reject official hosts by default, accept ONLY with explicit opt-in
    assert!(UpbitReadClient::new(UpbitConfig::new("https://api.upbit.com", test_creds())).is_err());
    assert!(UpbitReadClient::new(
        UpbitConfig::new("https://api.upbit.com", test_creds())
            .with_approved_external_read_hosts(true)
    )
    .is_ok());
    assert!(
        BithumbReadClient::new(BithumbConfig::new("https://api.bithumb.com", test_creds()))
            .is_err()
    );
    assert!(BithumbReadClient::new(
        BithumbConfig::new("https://api.bithumb.com", test_creds())
            .with_approved_external_read_hosts(true)
    )
    .is_ok());
    assert!(
        KorbitReadClient::new(KorbitConfig::new("https://api.korbit.co.kr", test_creds())).is_err()
    );
    assert!(KorbitReadClient::new(
        KorbitConfig::new("https://api.korbit.co.kr", test_creds())
            .with_approved_external_read_hosts(true)
    )
    .is_ok());

    // Order clients UNCONDITIONALLY reject official prod hosts even with opt-in flag set!
    assert!(UpbitOrderClient::new(
        UpbitConfig::new("https://api.upbit.com", test_creds())
            .with_approved_external_read_hosts(true)
    )
    .is_err());
    assert!(BithumbOrderClient::new(
        BithumbConfig::new("https://api.bithumb.com", test_creds())
            .with_approved_external_read_hosts(true)
    )
    .is_err());
    assert!(KorbitOrderClient::new(
        KorbitConfig::new("https://api.korbit.co.kr", test_creds())
            .with_approved_external_read_hosts(true)
    )
    .is_err());
}
