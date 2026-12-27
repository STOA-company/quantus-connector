//! GRVT EIP-712 typed-data builders for the 4 allowlisted schemas (`Order`, `OrderWithBuilderFee`,
//! `WalletLogin`, `AddAccountSignerWithBuilder`).
use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::adapters::grvt::{
    env::{grvt_is_valid_sub_account_id, grvt_normalize_address, is_valid_hex_prefixed},
    signing::{
        grvt_price_int, grvt_require_zero_builder_fee, grvt_scaled_int, GrvtEip712Domain,
        GrvtEip712Field, GrvtEip712PrimaryType, GrvtEip712TypedData, GrvtSignError,
        GRVT_BUILDER_FEE_UINT32, GRVT_PERMISSION_TRADE, GRVT_ZERO_ADDRESS, SIGNATURE_MAX_SECS,
        WALLET_LOGIN_MAX_SECS,
    },
};

const JS_SAFE_INTEGER_LIMIT: u64 = 1_u64 << 53;
const NS_PER_SEC: i128 = 1_000_000_000;

/// Single leg input for constructing an EIP-712 `Order` or `OrderWithBuilderFee` payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtOrderLegSignInput {
    pub instrument_hash: String,
    pub base_decimals: u32,
    pub size: Decimal,
    pub limit_price: Decimal,
    pub is_buying_asset: bool,
}

/// Complete order input for constructing an EIP-712 `Order` or `OrderWithBuilderFee` payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtOrderSignInput {
    pub chain_id: u64,
    pub sub_account_id: String,
    pub is_market: bool,
    pub time_in_force: String,
    pub post_only: bool,
    pub reduce_only: bool,
    pub legs: Vec<GrvtOrderLegSignInput>,
    pub builder: Option<String>,
    pub builder_fee: Option<String>,
    pub nonce: u32,
    pub expiration_ns: i64,
}

/// Builds a browser-safe `WalletLogin` EIP-712 typed data payload (`expiry <= 300s`).
pub fn grvt_wallet_login_typed_data(
    wallet: &str,
    chain_id: u64,
    nonce: u32,
    expiration_ns: i64,
    now_ns: i128,
) -> Result<GrvtEip712TypedData, GrvtSignError> {
    let signer = grvt_normalize_address(wallet).ok_or(GrvtSignError::InvalidAddress)?;
    check_expiry_window(expiration_ns, now_ns, WALLET_LOGIN_MAX_SECS)?;
    let mut message = Map::new();
    message.insert("signer".to_owned(), Value::String(signer));
    message.insert("nonce".to_owned(), Value::from(nonce));
    message.insert("expiration".to_owned(), encode_int64_wire(expiration_ns));
    Ok(GrvtEip712TypedData {
        domain: GrvtEip712Domain::for_chain(chain_id),
        primary_type: GrvtEip712PrimaryType::WalletLogin,
        types: wallet_login_types(),
        message,
    })
}

/// Builds a browser-safe `AddAccountSignerWithBuilder` EIP-712 payload (`Trade` only, 0 fee caps).
pub fn grvt_add_signer_typed_data(
    main_account_id: &str,
    signer: &str,
    builder_account_id: &str,
    chain_id: u64,
    nonce: u32,
    expiration_ns: i64,
    now_ns: i128,
) -> Result<GrvtEip712TypedData, GrvtSignError> {
    let main = grvt_normalize_address(main_account_id).ok_or(GrvtSignError::InvalidAddress)?;
    let signer_norm = grvt_normalize_address(signer).ok_or(GrvtSignError::InvalidAddress)?;
    let builder =
        grvt_normalize_address(builder_account_id).ok_or(GrvtSignError::InvalidAddress)?;
    check_expiry_window(expiration_ns, now_ns, SIGNATURE_MAX_SECS)?;
    let mut message = Map::new();
    message.insert("accountID".to_owned(), Value::String(main));
    message.insert("signer".to_owned(), Value::String(signer_norm));
    message.insert(
        "permissions".to_owned(),
        Value::String(GRVT_PERMISSION_TRADE.to_owned()),
    );
    message.insert("builderAccountID".to_owned(), Value::String(builder));
    message.insert(
        "maxFutureFeeRate".to_owned(),
        Value::from(GRVT_BUILDER_FEE_UINT32),
    );
    message.insert(
        "maxSpotFeeRate".to_owned(),
        Value::from(GRVT_BUILDER_FEE_UINT32),
    );
    message.insert("nonce".to_owned(), Value::from(nonce));
    message.insert("expiration".to_owned(), encode_int64_wire(expiration_ns));
    Ok(GrvtEip712TypedData {
        domain: GrvtEip712Domain::for_chain(chain_id),
        primary_type: GrvtEip712PrimaryType::AddAccountSignerWithBuilder,
        types: add_signer_types(),
        message,
    })
}

/// Builds an `Order` or `OrderWithBuilderFee` (strictly `builderFee == 0`) EIP-712 payload.
pub fn grvt_order_typed_data(
    input: &GrvtOrderSignInput,
) -> Result<GrvtEip712TypedData, GrvtSignError> {
    if !grvt_is_valid_sub_account_id(&input.sub_account_id) {
        return Err(GrvtSignError::InvalidSubAccountId);
    }
    let sub_u64 = input
        .sub_account_id
        .parse::<u64>()
        .map_err(|_| GrvtSignError::InvalidSubAccountId)?;
    let tif_code = sign_time_in_force_code(&input.time_in_force)?;
    if input.legs.is_empty() {
        return Err(GrvtSignError::InvalidTypedData("empty_order_legs"));
    }
    let wire_legs = build_order_legs(&input.legs)?;
    let mut message = Map::new();
    message.insert("subAccountID".to_owned(), encode_u64_wire(sub_u64));
    message.insert("isMarket".to_owned(), Value::Bool(input.is_market));
    message.insert("timeInForce".to_owned(), Value::from(tif_code));
    message.insert("postOnly".to_owned(), Value::Bool(input.post_only));
    message.insert("reduceOnly".to_owned(), Value::Bool(input.reduce_only));
    message.insert("legs".to_owned(), Value::Array(wire_legs));
    let active_builder = match input.builder.as_deref() {
        None | Some("" | "0" | GRVT_ZERO_ADDRESS) => None,
        Some(raw) => Some(grvt_normalize_address(raw).ok_or(GrvtSignError::InvalidAddress)?),
    };
    let (primary_type, types) = match active_builder {
        None => {
            if let Some(fee) = input.builder_fee.as_deref().filter(|s| !s.is_empty()) {
                grvt_require_zero_builder_fee(fee)?;
            }
            (GrvtEip712PrimaryType::Order, order_types(false))
        }
        Some(builder_addr) => {
            let fee_str = input
                .builder_fee
                .as_deref()
                .ok_or(GrvtSignError::BuilderFeeNonZero)?;
            grvt_require_zero_builder_fee(fee_str)?;
            message.insert("builder".to_owned(), Value::String(builder_addr));
            message.insert(
                "builderFee".to_owned(),
                Value::from(GRVT_BUILDER_FEE_UINT32),
            );
            (
                GrvtEip712PrimaryType::OrderWithBuilderFee,
                order_types(true),
            )
        }
    };
    message.insert("nonce".to_owned(), Value::from(input.nonce));
    message.insert(
        "expiration".to_owned(),
        encode_int64_wire(input.expiration_ns),
    );
    Ok(GrvtEip712TypedData {
        domain: GrvtEip712Domain::for_chain(input.chain_id),
        primary_type,
        types,
        message,
    })
}

fn build_order_legs(legs: &[GrvtOrderLegSignInput]) -> Result<Vec<Value>, GrvtSignError> {
    let mut out = Vec::with_capacity(legs.len());
    for leg in legs {
        if !is_valid_hex_prefixed(&leg.instrument_hash, 64) {
            return Err(GrvtSignError::InvalidInstrumentHash);
        }
        let contract_size = grvt_scaled_int(leg.size, leg.base_decimals)?;
        let limit_price = grvt_price_int(leg.limit_price)?;
        let mut obj = Map::new();
        obj.insert(
            "assetID".to_owned(),
            Value::String(leg.instrument_hash.clone()),
        );
        obj.insert("contractSize".to_owned(), encode_u64_wire(contract_size));
        obj.insert("limitPrice".to_owned(), encode_u64_wire(limit_price));
        obj.insert(
            "isBuyingContract".to_owned(),
            Value::Bool(leg.is_buying_asset),
        );
        out.push(Value::Object(obj));
    }
    Ok(out)
}

fn check_expiry_window(
    expiration_ns: i64,
    now_ns: i128,
    max_secs: i64,
) -> Result<(), GrvtSignError> {
    let remaining = i128::from(expiration_ns) - now_ns;
    let max_ns = i128::from(max_secs) * NS_PER_SEC;
    if remaining <= 0 || remaining > max_ns {
        return Err(GrvtSignError::InvalidExpiration);
    }
    Ok(())
}

fn sign_time_in_force_code(tif: &str) -> Result<u8, GrvtSignError> {
    match tif {
        "GOOD_TILL_TIME" => Ok(1),
        "ALL_OR_NONE" => Ok(2),
        "IMMEDIATE_OR_CANCEL" => Ok(3),
        "FILL_OR_KILL" => Ok(4),
        _ => Err(GrvtSignError::InvalidTimeInForce),
    }
}

fn encode_int64_wire(value: i64) -> Value {
    if value.unsigned_abs() >= JS_SAFE_INTEGER_LIMIT {
        Value::String(value.to_string())
    } else {
        Value::from(value)
    }
}

fn encode_u64_wire(value: u64) -> Value {
    if value >= JS_SAFE_INTEGER_LIMIT {
        Value::String(value.to_string())
    } else {
        Value::from(value)
    }
}

fn domain_fields() -> Vec<GrvtEip712Field> {
    vec![
        GrvtEip712Field::new("name", "string"),
        GrvtEip712Field::new("version", "string"),
        GrvtEip712Field::new("chainId", "uint256"),
    ]
}

fn order_leg_fields() -> Vec<GrvtEip712Field> {
    vec![
        GrvtEip712Field::new("assetID", "uint256"),
        GrvtEip712Field::new("contractSize", "uint64"),
        GrvtEip712Field::new("limitPrice", "uint64"),
        GrvtEip712Field::new("isBuyingContract", "bool"),
    ]
}

fn order_types(with_builder: bool) -> BTreeMap<String, Vec<GrvtEip712Field>> {
    let mut fields = vec![
        GrvtEip712Field::new("subAccountID", "uint64"),
        GrvtEip712Field::new("isMarket", "bool"),
        GrvtEip712Field::new("timeInForce", "uint8"),
        GrvtEip712Field::new("postOnly", "bool"),
        GrvtEip712Field::new("reduceOnly", "bool"),
        GrvtEip712Field::new("legs", "OrderLeg[]"),
    ];
    let primary = if with_builder {
        fields.push(GrvtEip712Field::new("builder", "address"));
        fields.push(GrvtEip712Field::new("builderFee", "uint32"));
        "OrderWithBuilderFee"
    } else {
        "Order"
    };
    fields.push(GrvtEip712Field::new("nonce", "uint32"));
    fields.push(GrvtEip712Field::new("expiration", "int64"));
    let mut map = BTreeMap::new();
    map.insert("EIP712Domain".to_owned(), domain_fields());
    map.insert(primary.to_owned(), fields);
    map.insert("OrderLeg".to_owned(), order_leg_fields());
    map
}

fn wallet_login_types() -> BTreeMap<String, Vec<GrvtEip712Field>> {
    let mut map = BTreeMap::new();
    map.insert("EIP712Domain".to_owned(), domain_fields());
    map.insert(
        "WalletLogin".to_owned(),
        vec![
            GrvtEip712Field::new("signer", "address"),
            GrvtEip712Field::new("nonce", "uint32"),
            GrvtEip712Field::new("expiration", "int64"),
        ],
    );
    map
}

fn add_signer_types() -> BTreeMap<String, Vec<GrvtEip712Field>> {
    let mut map = BTreeMap::new();
    map.insert("EIP712Domain".to_owned(), domain_fields());
    map.insert(
        "AddAccountSignerWithBuilder".to_owned(),
        vec![
            GrvtEip712Field::new("accountID", "address"),
            GrvtEip712Field::new("signer", "address"),
            GrvtEip712Field::new("permissions", "string"),
            GrvtEip712Field::new("builderAccountID", "address"),
            GrvtEip712Field::new("maxFutureFeeRate", "uint32"),
            GrvtEip712Field::new("maxSpotFeeRate", "uint32"),
            GrvtEip712Field::new("nonce", "uint32"),
            GrvtEip712Field::new("expiration", "int64"),
        ],
    );
    map
}
