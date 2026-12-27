//! Golden-vector tests verifying Hyperliquid L1 Phantom Agent and User-Signed EIP-712 signatures
//! bit-for-bit against official `hyperliquid-python-sdk/tests/signing_test.py` vectors.
use qb_types::Secret;
use rust_decimal::Decimal;

use crate::adapters::hyperliquid::{
    env::HlEnv,
    errors::HlErrorKind,
    order_wire::{
        HlGrouping, HlOrderTypeSpec, HlOrderWire, HlTimeInForce, HlTriggerKind, HlTypedL1Action,
    },
    signing::{
        hl_address_from_private_key, hl_recover_signer_from_digest, sign_digest_with_key,
        HlK256Signer, HlSignerConfig, HlSignerPort, InMemoryHlSignerKeyStore,
    },
    signing_eip712::{
        hl_action_hash, hl_approve_agent_digest, hl_approve_builder_fee_digest,
        hl_phantom_agent_digest,
    },
    signing_msgpack::HlMsgpackValue,
};

const OFFICIAL_SDK_TEST_KEY: &str =
    "0x0123456789012345678901234567890123456789012345678901234567890123";
const OFFICIAL_SDK_TEST_ADDR: &str = "0x14791697260e4c9a71f18484c9f997b308e59325";

fn dec(s: &str) -> Result<Decimal, rust_decimal::Error> {
    Decimal::from_str_exact(s)
}

fn sdk_signer(
    allow_mainnet: bool,
) -> Result<HlK256Signer<InMemoryHlSignerKeyStore>, Box<dyn std::error::Error>> {
    let store = InMemoryHlSignerKeyStore::new()
        .with_hex_key("sdk-test", &Secret::new(OFFICIAL_SDK_TEST_KEY.to_owned()))?;
    Ok(HlK256Signer::with_config(
        store,
        HlSignerConfig::new().with_allow_mainnet_signing(allow_mainnet),
    ))
}

#[test]
fn official_sdk_phantom_agent_hash_matches_production() -> Result<(), Box<dyn std::error::Error>> {
    let key = InMemoryHlSignerKeyStore::parse_private_key_hex(&Secret::new(
        OFFICIAL_SDK_TEST_KEY.to_owned(),
    ))?;
    assert_eq!(hl_address_from_private_key(&key)?, OFFICIAL_SDK_TEST_ADDR);

    let wire = HlOrderWire::build(
        4,
        true,
        dec("1670.1")?,
        dec("0.0147")?,
        false,
        HlOrderTypeSpec::Limit {
            tif: HlTimeInForce::Ioc,
        },
        None,
    )?;
    let action = HlTypedL1Action::Order {
        orders: vec![wire],
        grouping: HlGrouping::Na,
        builder: None,
    };
    let (mp, _) = action.to_msgpack_and_json()?;
    let hash = hl_action_hash(&mp, None, 1_677_777_606_040, None)?;
    assert_eq!(
        format!("0x{}", hex::encode(hash)),
        "0x0fcbeda5ae3c4950a548021552a4fea2226858c4453571bf3f24ba017eac2908"
    );
    Ok(())
}

#[test]
fn official_sdk_l1_order_signatures_match_mainnet_and_testnet(
) -> Result<(), Box<dyn std::error::Error>> {
    let signer = sdk_signer(true)?;
    let order = HlTypedL1Action::Order {
        orders: vec![HlOrderWire::build(
            1,
            true,
            dec("100")?,
            dec("100")?,
            false,
            HlOrderTypeSpec::Limit {
                tif: HlTimeInForce::Gtc,
            },
            None,
        )?],
        grouping: HlGrouping::Na,
        builder: None,
    };

    let main_sig = signer.sign_l1_action("sdk-test", HlEnv::Mainnet, &order, None, 0, None)?;
    assert_eq!(
        main_sig.signature.r_compact_hex(),
        "0xd65369825a9df5d80099e513cce430311d7d26ddf477f5b3a33d2806b100d78e"
    );
    assert_eq!(
        main_sig.signature.s_compact_hex(),
        "0x2b54116ff64054968aa237c20ca9ff68000f977c93289157748a3162b6ea940e"
    );
    assert_eq!(main_sig.signature.v, 28);
    assert_eq!(
        hl_recover_signer_from_digest(main_sig.digest, &main_sig.signature)?,
        OFFICIAL_SDK_TEST_ADDR
    );

    let test_sig = signer.sign_l1_action("sdk-test", HlEnv::Testnet, &order, None, 0, None)?;
    assert_eq!(
        test_sig.signature.r_compact_hex(),
        "0x82b2ba28e76b3d761093aaded1b1cdad4960b3af30212b343fb2e6cdfa4e3d54"
    );
    assert_eq!(
        test_sig.signature.s_compact_hex(),
        "0x6b53878fc99d26047f4d7e8c90eb98955a109f44209163f52d8dc4278cbbd9f5"
    );
    assert_eq!(test_sig.signature.v, 27);
    assert_eq!(
        hl_recover_signer_from_digest(test_sig.digest, &test_sig.signature)?,
        OFFICIAL_SDK_TEST_ADDR
    );

    // Debug formatting redacts signature & digest
    let dbg = format!("{main_sig:?}");
    assert!(!dbg.contains("d6536982"));
    assert!(!dbg.contains("2b54116f"));
    assert!(dbg.contains("[REDACTED]"));
    Ok(())
}

#[test]
fn official_sdk_l1_cloid_and_tpsl_signatures_match() -> Result<(), Box<dyn std::error::Error>> {
    let signer = sdk_signer(true)?;
    let with_cloid = HlTypedL1Action::Order {
        orders: vec![HlOrderWire::build(
            1,
            true,
            dec("100")?,
            dec("100")?,
            false,
            HlOrderTypeSpec::Limit {
                tif: HlTimeInForce::Gtc,
            },
            Some("0x00000000000000000000000000000001"),
        )?],
        grouping: HlGrouping::Na,
        builder: None,
    };
    let main_cloid =
        signer.sign_l1_action("sdk-test", HlEnv::Mainnet, &with_cloid, None, 0, None)?;
    assert_eq!(
        main_cloid.signature.r_compact_hex(),
        "0x41ae18e8239a56cacbc5dad94d45d0b747e5da11ad564077fcac71277a946e3"
    );
    assert_eq!(
        main_cloid.signature.s_compact_hex(),
        "0x3c61f667e747404fe7eea8f90ab0e76cc12ce60270438b2058324681a00116da"
    );
    assert_eq!(main_cloid.signature.v, 27);

    let test_cloid =
        signer.sign_l1_action("sdk-test", HlEnv::Testnet, &with_cloid, None, 0, None)?;
    assert_eq!(
        test_cloid.signature.r_compact_hex(),
        "0xeba0664bed2676fc4e5a743bf89e5c7501aa6d870bdb9446e122c9466c5cd16d"
    );
    assert_eq!(
        test_cloid.signature.s_compact_hex(),
        "0x7f3e74825c9114bc59086f1eebea2928c190fdfbfde144827cb02b85bbe90988"
    );
    assert_eq!(test_cloid.signature.v, 28);

    let tpsl_action = HlTypedL1Action::Order {
        orders: vec![HlOrderWire::build(
            1,
            true,
            dec("100")?,
            dec("100")?,
            false,
            HlOrderTypeSpec::Trigger {
                is_market: true,
                trigger_px: dec("103")?,
                tpsl: HlTriggerKind::Sl,
            },
            None,
        )?],
        grouping: HlGrouping::Na,
        builder: None,
    };
    let main_tp = signer.sign_l1_action("sdk-test", HlEnv::Mainnet, &tpsl_action, None, 0, None)?;
    assert_eq!(
        main_tp.signature.r_compact_hex(),
        "0x98343f2b5ae8e26bb2587daad3863bc70d8792b09af1841b6fdd530a2065a3f9"
    );
    assert_eq!(
        main_tp.signature.s_compact_hex(),
        "0x6b5bb6bb0633b710aa22b721dd9dee6d083646a5f8e581a20b545be6c1feb405"
    );
    assert_eq!(main_tp.signature.v, 27);

    let test_tp = signer.sign_l1_action("sdk-test", HlEnv::Testnet, &tpsl_action, None, 0, None)?;
    assert_eq!(
        test_tp.signature.r_compact_hex(),
        "0x971c554d917c44e0e1b6cc45d8f9404f32172a9d3b3566262347d0302896a2e4"
    );
    assert_eq!(
        test_tp.signature.s_compact_hex(),
        "0x206257b104788f80450f8e786c329daa589aa0b32ba96948201ae556d5637eac"
    );
    assert_eq!(test_tp.signature.v, 28);
    Ok(())
}

#[test]
fn official_sdk_vault_and_user_signed_digests_and_fail_closed_mainnet_guard(
) -> Result<(), Box<dyn std::error::Error>> {
    let default_signer = sdk_signer(false)?;
    let order = HlTypedL1Action::Order {
        orders: vec![HlOrderWire::build(
            1,
            true,
            dec("100")?,
            dec("100")?,
            false,
            HlOrderTypeSpec::Limit {
                tif: HlTimeInForce::Gtc,
            },
            None,
        )?],
        grouping: HlGrouping::Na,
        builder: None,
    };
    assert_eq!(
        default_signer
            .sign_l1_action("sdk-test", HlEnv::Mainnet, &order, None, 0, None)
            .err()
            .map(|e| e.kind),
        Some(HlErrorKind::LiveModeForbidden)
    );

    // Verify official SDK vault vector byte-for-byte via crate-internal hash + k256 digest signing
    let key = InMemoryHlSignerKeyStore::parse_private_key_hex(&Secret::new(
        OFFICIAL_SDK_TEST_KEY.to_owned(),
    ))?;
    let dummy = HlMsgpackValue::map(vec![
        ("type", HlMsgpackValue::str_val("dummy")),
        ("num", HlMsgpackValue::Uint(100_000_000_000)),
    ]);
    let vault = "0x1719884eb866cb12b2287399b15f7db5e7d775ea";
    let vault_hash = hl_action_hash(&dummy, Some(vault), 0, None)?;
    let vault_digest = hl_phantom_agent_digest(vault_hash, HlEnv::Mainnet);
    let main_v = sign_digest_with_key(&key, vault_digest)?;
    assert_eq!(
        main_v.signature.r_compact_hex(),
        "0x3c548db75e479f8012acf3000ca3a6b05606bc2ec0c29c50c515066a326239"
    );
    assert_eq!(
        main_v.signature.s_compact_hex(),
        "0x4d402be7396ce74fbba3795769cda45aec00dc3125a984f2a9f23177b190da2c"
    );
    assert_eq!(main_v.signature.v, 28);

    Ok(())
}

#[test]
fn user_signed_approve_builder_fee_and_agent_digests_match(
) -> Result<(), Box<dyn std::error::Error>> {
    let default_signer = sdk_signer(false)?;
    // Cross-verified against Python eth EIP-712 digest calculation
    let builder = "0x2222222222222222222222222222222222222222";
    let nonce = 1_763_769_600_000_u64;
    let abf_test = hl_approve_builder_fee_digest(HlEnv::Testnet, "0.01%", builder, nonce)?;
    assert_eq!(
        format!("0x{}", hex::encode(abf_test)),
        "0xb3af9772222b1895ea37fb5bffb0089e2d117f944500acf8284d3f0ef0696d5b"
    );
    let abf_main = hl_approve_builder_fee_digest(HlEnv::Mainnet, "0.01%", builder, nonce)?;
    assert_eq!(
        format!("0x{}", hex::encode(abf_main)),
        "0x34da69f5c7f5addb562e0af93a6c74ac1c0075c614564353661ad0e9e8f1091e"
    );
    let aa_test = hl_approve_agent_digest(
        HlEnv::Testnet,
        "0x1111111111111111111111111111111111111111",
        "quantus-agent",
        nonce,
    )?;
    assert_eq!(
        format!("0x{}", hex::encode(aa_test)),
        "0xe9056bfd7786b14c79b65867592a7e8f18beeff7a4bf0785ca3cf03923d4b100"
    );

    let signed_abf = default_signer.sign_approve_builder_fee(
        "sdk-test",
        HlEnv::Testnet,
        "0.01%",
        builder,
        nonce,
    )?;
    assert_eq!(signed_abf.digest, abf_test);
    assert_eq!(
        hl_recover_signer_from_digest(abf_test, &signed_abf.signature)?,
        signed_abf.signer_address
    );
    Ok(())
}
