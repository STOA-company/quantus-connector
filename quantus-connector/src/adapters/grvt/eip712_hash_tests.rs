//! Unit tests for pure EIP-712 encoding, hashing, and GRVT pysdk intermediate hash vectors.
use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde_json::{json, Value};

use crate::adapters::grvt::{
    eip712_encode::{encode_primitive, keccak256},
    eip712_hash::{
        grvt_eip712_digest, grvt_eip712_domain_separator, grvt_eip712_encode_type,
        grvt_eip712_struct_hash,
    },
    signing::{GrvtEip712Domain, GrvtEip712Field, GrvtEip712PrimaryType, GrvtSignError},
    signing_typed::{grvt_order_typed_data, GrvtOrderLegSignInput, GrvtOrderSignInput},
};

type UnitResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn pysdk_intermediate_domain_struct_and_final_digest_match_exact_bytes() -> UnitResult {
    let input = GrvtOrderSignInput {
        chain_id: 326,
        sub_account_id: "8289849667772468".to_owned(),
        is_market: false,
        time_in_force: "GOOD_TILL_TIME".to_owned(),
        post_only: false,
        reduce_only: false,
        legs: vec![GrvtOrderLegSignInput {
            instrument_hash: "0x030501".to_owned(),
            base_decimals: 9,
            size: Decimal::from_str_exact("1.013")?,
            limit_price: Decimal::from_str_exact("68900.5")?,
            is_buying_asset: false,
        }],
        builder: None,
        builder_fee: None,
        nonce: 828_700_936,
        expiration_ns: 1_730_800_479_321_350_000,
    };
    let typed = grvt_order_typed_data(&input)?;
    let encoded_type = grvt_eip712_encode_type("Order", &typed.types)?;
    assert_eq!(
        encoded_type,
        "Order(uint64 subAccountID,bool isMarket,uint8 timeInForce,bool postOnly,bool reduceOnly,OrderLeg[] legs,uint32 nonce,int64 expiration)OrderLeg(uint256 assetID,uint64 contractSize,uint64 limitPrice,bool isBuyingContract)"
    );
    let domain_sep = grvt_eip712_domain_separator(&typed.domain)?;
    assert_eq!(
        hex::encode(domain_sep),
        "1254f97f8495f704630a238cbcd898a4b8ab20d77bb93e17049d3445f4f81f16"
    );
    let struct_hash = grvt_eip712_struct_hash(&typed)?;
    assert_eq!(
        hex::encode(struct_hash),
        "41650c08ab6e720f899307d7c2b4381a10c1301888375cec2dfefd6a583859eb"
    );
    let digest = grvt_eip712_digest(&typed)?;
    assert_eq!(
        hex::encode(digest),
        "03cb7ca7b353969ab2c00ff92fd472f81f59a84d28fa1aa39128176f21062982"
    );
    Ok(())
}

#[test]
fn primitive_encoding_covers_uint_int_bytes_address_bool_string() -> UnitResult {
    assert_eq!(
        encode_primitive("string", &json!("Trade"))?,
        keccak256(b"Trade")
    );
    assert_eq!(
        encode_primitive("bytes", &json!("0xdeadbeef"))?,
        keccak256(&[0xde, 0xad, 0xbe, 0xef])
    );
    assert_eq!(encode_primitive("bytes", &json!("0x"))?, keccak256(&[]));
    let mut b4_want = [0_u8; 32];
    b4_want
        .get_mut(..4)
        .ok_or("b4")?
        .copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
    assert_eq!(encode_primitive("bytes4", &json!("0xdeadbeef"))?, b4_want);

    assert_eq!(
        encode_primitive("uint256", &json!("0x030501"))?,
        encode_primitive("uint256", &json!("197889"))?
    );
    assert_eq!(
        encode_primitive(
            "uint256",
            &json!(
                "115792089237316195423570985008687907853269984665640564039457584007913129639935"
            )
        )?,
        [0xff_u8; 32]
    );
    assert_eq!(
        encode_primitive("int8", &json!(-128))?,
        [
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff, 0xff, 0x80
        ]
    );
    assert_eq!(
        encode_primitive("int8", &json!("-128"))?,
        encode_primitive("int8", &json!(-128))?
    );
    let mut i256_min = [0_u8; 32];
    if let Some(first) = i256_min.first_mut() {
        *first = 0x80;
    }
    assert_eq!(
        encode_primitive(
            "int256",
            &json!(
                "-57896044618658097711785492504343953926634992332820282019728792003956564819968"
            )
        )?,
        i256_min
    );
    assert_eq!(encode_primitive("bool", &json!(true))?.last(), Some(&1));
    assert_eq!(encode_primitive("bool", &json!(false))?.last(), Some(&0));
    Ok(())
}

#[test]
fn primitive_encoding_rejects_overflow_negatives_bad_hex_and_bad_types() {
    let bad_cases: &[(&str, Value)] = &[
        ("uint8", json!(256)),
        ("uint8", json!(-1)),
        ("uint64", json!("-1")),
        (
            "uint256",
            json!("115792089237316195423570985008687907853269984665640564039457584007913129639936"),
        ),
        ("uint256", json!("0x")),
        ("uint256", json!("0xzz")),
        ("int8", json!(128)),
        ("int8", json!(-129)),
        ("int8", json!("128")),
        ("int8", json!("-129")),
        (
            "int256",
            json!("-57896044618658097711785492504343953926634992332820282019728792003956564819969"),
        ),
        ("bytes4", json!("0xdead")),
        ("bytes", json!("0x123")),
        ("address", json!("0x1234")),
        ("bool", json!("true")),
        ("uint7", json!(1)),
        ("bytes0", json!("0x")),
        ("bytes33", json!("0x00")),
        ("float64", json!(1)),
    ];
    for (ty, val) in bad_cases {
        assert!(
            matches!(
                encode_primitive(ty, val),
                Err(GrvtSignError::InvalidTypedData(_))
            ),
            "expected failure for {ty} = {val}"
        );
    }
}

#[test]
fn encode_type_sorts_subtypes_and_domain_guards_fail_closed() -> UnitResult {
    let mut types = BTreeMap::new();
    types.insert(
        "Order".to_owned(),
        vec![
            GrvtEip712Field::new("z", "Zeta"),
            GrvtEip712Field::new("a", "Alpha[]"),
        ],
    );
    types.insert("Zeta".to_owned(), vec![GrvtEip712Field::new("v", "uint8")]);
    types.insert("Alpha".to_owned(), vec![GrvtEip712Field::new("v", "uint8")]);
    assert_eq!(
        grvt_eip712_encode_type("Order", &types)?,
        "Order(Zeta z,Alpha[] a)Alpha(uint8 v)Zeta(uint8 v)"
    );

    let bad_name = GrvtEip712Domain {
        name: "Other".to_owned(),
        version: "0".to_owned(),
        chain_id: 326,
    };
    assert!(matches!(
        grvt_eip712_domain_separator(&bad_name),
        Err(GrvtSignError::InvalidTypedData("invalid_domain_name"))
    ));
    let zero_chain = GrvtEip712Domain::for_chain(0);
    assert!(matches!(
        grvt_eip712_domain_separator(&zero_chain),
        Err(GrvtSignError::InvalidTypedData("invalid_domain_chain_id"))
    ));
    let _ = GrvtEip712PrimaryType::Order;
    Ok(())
}
