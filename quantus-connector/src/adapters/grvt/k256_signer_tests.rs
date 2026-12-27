//! Unit tests for `GrvtK256Eip712Signer`, `GrvtConnectService` signature binding, and guard edges.
use qb_types::Secret;
use rust_decimal::Decimal;
use serde_json::json;
use sha3::{Digest, Keccak256};

use crate::adapters::grvt::{
    connect_state::verify_wallet_sig,
    connect_types::GrvtConnectError,
    eip712_encode::keccak256,
    eip712_hash::{grvt_eip712_digest, grvt_eip712_domain_separator, grvt_eip712_struct_hash},
    env::GrvtEnv,
    k256_signer::{
        grvt_address_from_private_key, GrvtK256Eip712Signer, GrvtK256SignerConfig,
        InMemoryGrvtSignerKeyStore,
    },
    signing::{GrvtEip712Field, GrvtEip712PrimaryType, GrvtEip712SignerPort, GrvtSignError},
    signing_typed::{
        grvt_add_signer_typed_data, grvt_order_typed_data, grvt_wallet_login_typed_data,
        GrvtOrderLegSignInput, GrvtOrderSignInput,
    },
};

type UnitResult = Result<(), Box<dyn std::error::Error>>;

const ANVIL_KEY_0: &str = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
const ANVIL_ADDR_0: &str = "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266";
const ANVIL_KEY_1: &str = "0x59c6995e998f97a5a0044966f0945389dc9e86dae88c7a8412f4603b6b78690d";
const BUILDER: &str = "0x2222222222222222222222222222222222222222";
const MAIN: &str = "0x3333333333333333333333333333333333333333";
const NOW_NS: i128 = 1_763_769_600_000_000_000;

fn u64_word(v: u64) -> [u8; 32] {
    let mut b = [0_u8; 32];
    if let Some(t) = b.get_mut(24..32) {
        t.copy_from_slice(&v.to_be_bytes());
    }
    b
}

fn addr_word(addr: &str) -> Result<[u8; 32], Box<dyn std::error::Error>> {
    let mut b = [0_u8; 32];
    let dst = b.get_mut(12..32).ok_or("addr")?;
    hex::decode_to_slice(addr.strip_prefix("0x").ok_or("0x")?, dst)?;
    Ok(b)
}

#[test]
fn reference_keccak_hashes_match_wallet_login_add_signer_and_builder_order() -> UnitResult {
    let exp_login = i64::try_from(NOW_NS + 120_000_000_000)?;
    let exp_auth = i64::try_from(NOW_NS + 3_600_000_000_000)?;
    let login = grvt_wallet_login_typed_data(ANVIL_ADDR_0, 326, 77, exp_login, NOW_NS)?;
    let mut lh = Keccak256::new();
    lh.update(keccak256(
        b"WalletLogin(address signer,uint32 nonce,int64 expiration)",
    ));
    lh.update(addr_word(ANVIL_ADDR_0)?);
    lh.update(u64_word(77));
    lh.update(u64_word(u64::try_from(exp_login)?));
    assert_eq!(
        grvt_eip712_struct_hash(&login)?,
        <[u8; 32]>::from(lh.finalize())
    );

    let auth = grvt_add_signer_typed_data(MAIN, ANVIL_ADDR_0, BUILDER, 326, 88, exp_auth, NOW_NS)?;
    let mut ah = Keccak256::new();
    ah.update(keccak256(
        b"AddAccountSignerWithBuilder(address accountID,address signer,string permissions,address builderAccountID,uint32 maxFutureFeeRate,uint32 maxSpotFeeRate,uint32 nonce,int64 expiration)",
    ));
    ah.update(addr_word(MAIN)?);
    ah.update(addr_word(ANVIL_ADDR_0)?);
    ah.update(keccak256(b"Trade"));
    ah.update(addr_word(BUILDER)?);
    ah.update(u64_word(0));
    ah.update(u64_word(0));
    ah.update(u64_word(88));
    ah.update(u64_word(u64::try_from(exp_auth)?));
    assert_eq!(
        grvt_eip712_struct_hash(&auth)?,
        <[u8; 32]>::from(ah.finalize())
    );

    let builder_ord = grvt_order_typed_data(&GrvtOrderSignInput {
        chain_id: 326,
        sub_account_id: "123456789001".to_owned(),
        is_market: false,
        time_in_force: "GOOD_TILL_TIME".to_owned(),
        post_only: false,
        reduce_only: false,
        legs: vec![GrvtOrderLegSignInput {
            instrument_hash: "0x030501".to_owned(),
            base_decimals: 9,
            size: Decimal::from_str_exact("1")?,
            limit_price: Decimal::from_str_exact("100")?,
            is_buying_asset: true,
        }],
        builder: Some(BUILDER.to_owned()),
        builder_fee: Some("0".to_owned()),
        nonce: 99,
        expiration_ns: exp_auth,
    })?;
    let mut final_h = Keccak256::new();
    final_h.update([0x19_u8, 0x01_u8]);
    final_h.update(grvt_eip712_domain_separator(&builder_ord.domain)?);
    final_h.update(grvt_eip712_struct_hash(&builder_ord)?);
    assert_eq!(
        grvt_eip712_digest(&builder_ord)?,
        <[u8; 32]>::from(final_h.finalize())
    );
    Ok(())
}

#[test]
fn connect_verify_wallet_sig_and_schema_guard_edges_work_with_k256() -> UnitResult {
    let store = InMemoryGrvtSignerKeyStore::new()
        .with_hex_key("owner", &Secret::new(ANVIL_KEY_0.to_owned()))?
        .with_hex_key("other", &Secret::new(ANVIL_KEY_1.to_owned()))?;
    assert_eq!(store.len(), 2);
    assert!(!store.is_empty());
    let signer = GrvtK256Eip712Signer::with_config(store, GrvtK256SignerConfig::new());

    let to_hex =
        |sig: &crate::adapters::grvt::signing::GrvtSignedDigest| -> Result<String, &'static str> {
            Ok(format!(
                "0x{}{}{:02x}",
                sig.r.strip_prefix("0x").ok_or("r")?,
                sig.s.strip_prefix("0x").ok_or("s")?,
                sig.v
            ))
        };
    let exp = i64::try_from(NOW_NS + 120_000_000_000)?;
    let login = grvt_wallet_login_typed_data(ANVIL_ADDR_0, 326, 7, exp, NOW_NS)?;
    let ok_hex = to_hex(&signer.sign_order_typed_data(&login, "owner")?)?;
    assert!(verify_wallet_sig(&login, &ok_hex, ANVIL_ADDR_0, &signer).is_ok());

    let wrong_hex = to_hex(&signer.sign_order_typed_data(&login, "other")?)?;
    assert_eq!(
        verify_wallet_sig(&login, &wrong_hex, ANVIL_ADDR_0, &signer),
        Err(GrvtConnectError::SignatureMismatch)
    );

    let auth = grvt_add_signer_typed_data(MAIN, ANVIL_ADDR_0, BUILDER, 326, 8, exp, NOW_NS)?;
    let auth_ok = to_hex(&signer.sign_order_typed_data(&auth, "owner")?)?;
    assert!(verify_wallet_sig(&auth, &auth_ok, ANVIL_ADDR_0, &signer).is_ok());
    let auth_bad = to_hex(&signer.sign_order_typed_data(&auth, "other")?)?;
    assert_eq!(
        verify_wallet_sig(&auth, &auth_bad, ANVIL_ADDR_0, &signer),
        Err(GrvtConnectError::SignatureMismatch)
    );
    Ok(())
}

#[test]
fn schema_guard_edges_forbidden_types_and_invalid_keys_fail_closed() -> UnitResult {
    let store = InMemoryGrvtSignerKeyStore::new()
        .with_hex_key("owner", &Secret::new(ANVIL_KEY_0.to_owned()))?;
    let signer = GrvtK256Eip712Signer::new(store);
    let exp = i64::try_from(NOW_NS + 120_000_000_000)?;
    let login = grvt_wallet_login_typed_data(ANVIL_ADDR_0, 326, 7, exp, NOW_NS)?;

    let mut bad_auth = grvt_add_signer_typed_data(
        MAIN,
        ANVIL_ADDR_0,
        BUILDER,
        326,
        9,
        i64::try_from(NOW_NS + 3_600_000_000_000)?,
        NOW_NS,
    )?;
    bad_auth
        .message
        .insert("permissions".to_owned(), json!("Withdraw"));
    assert!(matches!(
        grvt_eip712_digest(&bad_auth),
        Err(GrvtSignError::InvalidTypedData(
            "add_signer_permissions_must_be_trade"
        ))
    ));
    bad_auth
        .message
        .insert("permissions".to_owned(), json!("Trade"));
    bad_auth
        .message
        .insert("maxFutureFeeRate".to_owned(), json!(1_u32));
    assert_eq!(
        grvt_eip712_digest(&bad_auth),
        Err(GrvtSignError::BuilderFeeNonZero)
    );

    for bad_type in ["Transfer", "Withdrawal", "Vault"] {
        let mut forbidden = login.clone();
        forbidden.types.insert(
            bad_type.to_owned(),
            vec![GrvtEip712Field::new("amount", "uint256")],
        );
        assert!(matches!(
            grvt_eip712_digest(&forbidden),
            Err(GrvtSignError::InvalidTypedData(
                "forbidden_money_movement_type"
            ))
        ));
    }

    let zero_key = Secret::new([0_u8; 32]);
    assert!(matches!(
        grvt_address_from_private_key(&zero_key),
        Err(GrvtSignError::SignerFailure(_))
    ));
    assert!(matches!(
        signer.sign_order_typed_data(&login, "missing-ref"),
        Err(GrvtSignError::SignerFailure(_))
    ));
    assert!(matches!(
        signer.sign_order_typed_data(&login, "  "),
        Err(GrvtSignError::SignerFailure(_))
    ));
    Ok(())
}

#[test]
fn all_four_official_pysdk_order_vectors_match_byte_for_byte() -> UnitResult {
    // Public test key from gravity-technologies/grvt-pysdk, `tests/pysdk/test_grvt_raw_signing.py`.
    let key =
        Secret::new("f7934647276a6e1fa0af3f4467b4b8ddaf45d25a7368fa1a295eef49a446819d".to_owned());
    let store = InMemoryGrvtSignerKeyStore::new().with_hex_key("pysdk", &key)?;
    let signer = GrvtK256Eip712Signer::new(store);
    let vectors = [
        (
            "1.013",
            "68900.5",
            "0xb00512d986a718b15136a8ba23de1c1ec84bbdb9958629cbbe4909bae620bb04",
            "0x79f706de61c68cc14d7734594b5d8689df2b2a7b25951f9a3f61d799f4327ffc",
        ),
        (
            "1.123123123",
            "68900.777123479",
            "0x365ec79d299c8bcd5f2acff89faf741a90ca02a4b8a6b1b1a5d4f3d16130f9f0",
            "0x465129bca7855f008ea5bc22fe3ee630e4a8e3b9b99c1745631deef29957048a",
        ),
        (
            "1.1231231234",
            "68900.7771234794",
            "0x365ec79d299c8bcd5f2acff89faf741a90ca02a4b8a6b1b1a5d4f3d16130f9f0",
            "0x465129bca7855f008ea5bc22fe3ee630e4a8e3b9b99c1745631deef29957048a",
        ),
        (
            "1.1231231239",
            "68900.7771234799",
            "0x365ec79d299c8bcd5f2acff89faf741a90ca02a4b8a6b1b1a5d4f3d16130f9f0",
            "0x465129bca7855f008ea5bc22fe3ee630e4a8e3b9b99c1745631deef29957048a",
        ),
    ];
    for (sz, px, want_r, want_s) in vectors {
        let td = grvt_order_typed_data(&GrvtOrderSignInput {
            chain_id: 326,
            sub_account_id: "8289849667772468".to_owned(),
            is_market: false,
            time_in_force: "GOOD_TILL_TIME".to_owned(),
            post_only: false,
            reduce_only: false,
            legs: vec![GrvtOrderLegSignInput {
                instrument_hash: "0x030501".to_owned(),
                base_decimals: 9,
                size: Decimal::from_str_exact(sz)?,
                limit_price: Decimal::from_str_exact(px)?,
                is_buying_asset: false,
            }],
            builder: None,
            builder_fee: None,
            nonce: 828_700_936,
            expiration_ns: 1_730_800_479_321_350_000,
        })?;
        let signed = signer.sign_order_typed_data(&td, "pysdk")?;
        assert_eq!(signed.r, want_r);
        assert_eq!(signed.s, want_s);
        assert_eq!(signed.v, 28);
    }
    Ok(())
}

#[test]
fn chain_id_allowlist_rejects_unsupported_and_gates_mainnet() -> UnitResult {
    let mk = |allow_main: bool| -> Result<GrvtK256Eip712Signer<_>, Box<dyn std::error::Error>> {
        let ks = InMemoryGrvtSignerKeyStore::new()
            .with_hex_key("o", &Secret::new(ANVIL_KEY_0.to_owned()))?;
        Ok(GrvtK256Eip712Signer::with_config(
            ks,
            GrvtK256SignerConfig::new().with_allow_mainnet_chain_id(allow_main),
        ))
    };
    let (test_s, main_s) = (mk(false)?, mk(true)?);
    let exp = i64::try_from(NOW_NS + 120_000_000_000)?;
    let mut td =
        grvt_wallet_login_typed_data(ANVIL_ADDR_0, GrvtEnv::Testnet.chain_id(), 7, exp, NOW_NS)?;
    assert_eq!(test_s.sign_order_typed_data(&td, "o")?.signer, ANVIL_ADDR_0);
    assert_eq!(main_s.sign_order_typed_data(&td, "o")?.signer, ANVIL_ADDR_0);

    td.domain.chain_id = GrvtEnv::Prod.chain_id();
    let main_err = Err(GrvtSignError::SignerFailure(
        "mainnet_chain_id_forbidden".into(),
    ));
    assert_eq!(test_s.sign_order_typed_data(&td, "o"), main_err);
    assert_eq!(main_s.sign_order_typed_data(&td, "o")?.signer, ANVIL_ADDR_0);

    let bad = Err(GrvtSignError::SignerFailure(
        "unsupported_grvt_chain_id".into(),
    ));
    for id in [0_u64, 1, 11_155_111] {
        td.domain.chain_id = id;
        assert_eq!(test_s.sign_order_typed_data(&td, "o"), bad);
        assert_eq!(main_s.sign_order_typed_data(&td, "o"), bad);
    }
    Ok(())
}

#[test]
fn primary_type_allowlist_is_pinned_to_four_grvt_schemas() -> UnitResult {
    let all = [
        GrvtEip712PrimaryType::Order,
        GrvtEip712PrimaryType::OrderWithBuilderFee,
        GrvtEip712PrimaryType::WalletLogin,
        GrvtEip712PrimaryType::AddAccountSignerWithBuilder,
    ];
    for variant in all {
        let expected = match variant {
            GrvtEip712PrimaryType::Order => "Order",
            GrvtEip712PrimaryType::OrderWithBuilderFee => "OrderWithBuilderFee",
            GrvtEip712PrimaryType::WalletLogin => "WalletLogin",
            GrvtEip712PrimaryType::AddAccountSignerWithBuilder => "AddAccountSignerWithBuilder",
        };
        assert_eq!(variant.as_str(), expected);
        assert_eq!(
            serde_json::from_value::<GrvtEip712PrimaryType>(json!(expected))?,
            variant
        );
    }
    for bad in ["Withdrawal", "Transfer", "Vault", "Deposit", "Bridge"] {
        assert!(serde_json::from_value::<GrvtEip712PrimaryType>(json!(bad)).is_err());
    }
    Ok(())
}
