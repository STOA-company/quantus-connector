//! GRVT EIP-712 core constants, zero-fee lock, exact decimal integer scaling, deterministic
//! client order IDs, signature splitting, and `GrvtEip712SignerPort` cryptographic abstraction.
//!
//! Money-movement types (`Withdrawal`, `Transfer`, `Vault`) are intentionally absent.
//! No hand-rolled `secp256k1` or `keccak256` exists in this crate.
use std::{collections::BTreeMap, fmt};

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::adapters::grvt::env::grvt_is_valid_address;

pub const GRVT_DOMAIN_NAME: &str = "GRVT Exchange";
pub const GRVT_DOMAIN_VERSION: &str = "0";
pub const GRVT_PERMISSION_TRADE: &str = "Trade";
pub const GRVT_BUILDER_FEE_STR: &str = "0";
pub const GRVT_BUILDER_FEE_UINT32: u32 = 0;
pub const GRVT_PRICE_MULTIPLIER: u64 = 1_000_000_000;
pub const WALLET_LOGIN_MAX_SECS: i64 = 300;
pub const SIGNATURE_MAX_SECS: i64 = 30 * 24 * 3600;
pub const GRVT_ZERO_ADDRESS: &str = "0x0000000000000000000000000000000000000000";

const MAX_SCALED_DECIMALS: u32 = 18;

/// The ONLY 4 EIP-712 primary types supported by GRVT integration (zero withdrawal/transfer types).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GrvtEip712PrimaryType {
    Order,
    OrderWithBuilderFee,
    WalletLogin,
    AddAccountSignerWithBuilder,
}

impl GrvtEip712PrimaryType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Order => "Order",
            Self::OrderWithBuilderFee => "OrderWithBuilderFee",
            Self::WalletLogin => "WalletLogin",
            Self::AddAccountSignerWithBuilder => "AddAccountSignerWithBuilder",
        }
    }
}

/// EIP-712 domain separator for GRVT (`name`, `version`, `chainId`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrvtEip712Domain {
    pub name: String,
    pub version: String,
    #[serde(rename = "chainId")]
    pub chain_id: u64,
}

impl GrvtEip712Domain {
    pub fn for_chain(chain_id: u64) -> Self {
        Self {
            name: GRVT_DOMAIN_NAME.to_owned(),
            version: GRVT_DOMAIN_VERSION.to_owned(),
            chain_id,
        }
    }
}

/// Single field entry in an EIP-712 struct type definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrvtEip712Field {
    pub name: String,
    #[serde(rename = "type")]
    pub field_type: String,
}

impl GrvtEip712Field {
    pub(crate) fn new(name: &str, field_type: &str) -> Self {
        Self {
            name: name.to_owned(),
            field_type: field_type.to_owned(),
        }
    }
}

/// Browser `eth_signTypedData_v4`-compatible EIP-712 typed data payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrvtEip712TypedData {
    pub domain: GrvtEip712Domain,
    #[serde(rename = "primaryType")]
    pub primary_type: GrvtEip712PrimaryType,
    pub types: BTreeMap<String, Vec<GrvtEip712Field>>,
    pub message: Map<String, Value>,
}

impl GrvtEip712TypedData {
    pub fn to_eth_sign_typed_data_v4_json(&self) -> Result<Value, GrvtSignError> {
        serde_json::to_value(self).map_err(|_| GrvtSignError::InvalidTypedData("serialize_failed"))
    }

    pub fn message_str(&self, key: &str) -> Option<&str> {
        self.message.get(key).and_then(Value::as_str)
    }

    pub fn message_u32(&self, key: &str) -> Option<u32> {
        match self.message.get(key)? {
            Value::Number(num) => num.as_u64().and_then(|v| u32::try_from(v).ok()),
            Value::String(text) => text.parse::<u32>().ok(),
            Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
        }
    }

    pub fn message_i64(&self, key: &str) -> Option<i64> {
        match self.message.get(key)? {
            Value::Number(num) => num.as_i64(),
            Value::String(text) => text.parse::<i64>().ok(),
            Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
        }
    }
}

/// ECDSA `(r, s, v)` signature components (`r`/`s` = `0x` + 64 lowercase hex, `v` in `{27, 28}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtSignatureVrs {
    pub r: String,
    pub s: String,
    pub v: u8,
}

impl GrvtSignatureVrs {
    pub fn validate(&self) -> Result<(), GrvtSignError> {
        if !is_hex32(&self.r) || !is_hex32(&self.s) {
            return Err(GrvtSignError::InvalidSignatureFormat);
        }
        if !matches!(self.v, 27 | 28) {
            return Err(GrvtSignError::InvalidSignatureV);
        }
        Ok(())
    }
}

/// Signed EIP-712 digest returned by [`GrvtEip712SignerPort::sign_order_typed_data`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtSignedDigest {
    pub signer: String,
    pub r: String,
    pub s: String,
    pub v: u8,
}

impl GrvtSignedDigest {
    pub fn validate(&self) -> Result<(), GrvtSignError> {
        if !grvt_is_valid_address(&self.signer) {
            return Err(GrvtSignError::InvalidAddress);
        }
        if !is_hex32(&self.r) || !is_hex32(&self.s) {
            return Err(GrvtSignError::InvalidSignatureFormat);
        }
        if !matches!(self.v, 27 | 28) {
            return Err(GrvtSignError::InvalidSignatureV);
        }
        Ok(())
    }
}

/// Signing, scaling, or signature verification error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrvtSignError {
    BuilderFeeNonZero,
    NegativeValue,
    ScaleOverflow,
    InvalidAddress,
    InvalidSubAccountId,
    InvalidTimeInForce,
    InvalidInstrumentHash,
    InvalidExpiration,
    InvalidSignatureFormat,
    InvalidSignatureV,
    InvalidTypedData(&'static str),
    SignatureMismatch,
    SignerFailure(String),
}

impl fmt::Display for GrvtSignError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BuilderFeeNonZero => f.write_str("grvt builder fee must be exactly 0"),
            Self::NegativeValue => f.write_str("grvt scaled integer cannot be negative"),
            Self::ScaleOverflow => f.write_str("grvt scaled integer overflow"),
            Self::InvalidAddress => f.write_str("grvt invalid ethereum address"),
            Self::InvalidSubAccountId => f.write_str("grvt invalid numeric sub_account_id"),
            Self::InvalidTimeInForce => f.write_str("grvt invalid time_in_force for signing"),
            Self::InvalidInstrumentHash => f.write_str("grvt invalid instrument_hash"),
            Self::InvalidExpiration => f.write_str("grvt signature expiration out of bounds"),
            Self::InvalidSignatureFormat => f.write_str("grvt signature must be 65-byte hex"),
            Self::InvalidSignatureV => f.write_str("grvt signature v must be 27 or 28"),
            Self::InvalidTypedData(reason) => write!(f, "grvt invalid typed data: {reason}"),
            Self::SignatureMismatch => f.write_str("grvt wallet signature mismatch"),
            Self::SignerFailure(reason) => write!(f, "grvt signer error: {reason}"),
        }
    }
}

impl std::error::Error for GrvtSignError {}

/// Cryptographic signing & wallet recovery port (implemented externally with `k256` + `sha3`).
pub trait GrvtEip712SignerPort: Send + Sync {
    fn sign_order_typed_data(
        &self,
        typed_data: &GrvtEip712TypedData,
        signer_key_ref: &str,
    ) -> Result<GrvtSignedDigest, GrvtSignError>;

    fn recover_wallet_signer(
        &self,
        typed_data: &GrvtEip712TypedData,
        sig: &GrvtSignatureVrs,
    ) -> Result<String, GrvtSignError>;
}

/// Enforces that `builder_fee` parses as a finite exact `Decimal` equal to `0`.
pub fn grvt_require_zero_builder_fee(value: &str) -> Result<(), GrvtSignError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(GrvtSignError::BuilderFeeNonZero);
    }
    let parsed = Decimal::from_str_exact(trimmed).map_err(|_| GrvtSignError::BuilderFeeNonZero)?;
    if !parsed.is_zero() {
        return Err(GrvtSignError::BuilderFeeNonZero);
    }
    Ok(())
}

/// Exact integer scaling matching `grvt-pysdk`: `trunc(value * 10^base_decimals)` toward zero.
pub fn grvt_scaled_int(value: Decimal, base_decimals: u32) -> Result<u64, GrvtSignError> {
    if value.is_sign_negative() {
        return Err(GrvtSignError::NegativeValue);
    }
    if base_decimals > MAX_SCALED_DECIMALS {
        return Err(GrvtSignError::ScaleOverflow);
    }
    let mantissa = value.mantissa();
    let scale = value.scale();
    let scaled: i128 = if base_decimals >= scale {
        let factor = 10_i128
            .checked_pow(base_decimals - scale)
            .ok_or(GrvtSignError::ScaleOverflow)?;
        mantissa
            .checked_mul(factor)
            .ok_or(GrvtSignError::ScaleOverflow)?
    } else {
        let shift = scale - base_decimals;
        if shift >= 29 {
            0
        } else {
            let divisor = 10_i128
                .checked_pow(shift)
                .ok_or(GrvtSignError::ScaleOverflow)?;
            mantissa / divisor
        }
    };
    u64::try_from(scaled).map_err(|_| GrvtSignError::ScaleOverflow)
}

/// Exact price integer scaling: `trunc(value * 10^9)` toward zero (`GRVT_PRICE_MULTIPLIER`).
pub fn grvt_price_int(value: Decimal) -> Result<u64, GrvtSignError> {
    grvt_scaled_int(value, 9)
}

/// Deterministic GRVT `client_order_id` in `[2^63, 2^64 - 1]` matching Python `grvt_client_order_id`.
pub fn grvt_client_order_id(client_key: &str) -> String {
    let digest = Sha256::digest(client_key.as_bytes());
    let mut head = [0_u8; 8];
    if let Some(prefix) = digest.get(..8) {
        head.copy_from_slice(prefix);
    }
    let top_u64 = u64::from_be_bytes(head);
    let bounded = (1_u64 << 63) | (top_u64 & ((1_u64 << 63) - 1));
    bounded.to_string()
}

/// Splits a 65-byte hex wallet signature (`0x` optional) into normalized `(r, s, v)`.
pub fn grvt_split_signature_hex(raw: &str) -> Result<GrvtSignatureVrs, GrvtSignError> {
    let body = raw.strip_prefix("0x").unwrap_or(raw);
    if body.len() != 130 || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(GrvtSignError::InvalidSignatureFormat);
    }
    let bytes = hex::decode(body).map_err(|_| GrvtSignError::InvalidSignatureFormat)?;
    let r_slice = bytes
        .get(0..32)
        .ok_or(GrvtSignError::InvalidSignatureFormat)?;
    let s_slice = bytes
        .get(32..64)
        .ok_or(GrvtSignError::InvalidSignatureFormat)?;
    let v_raw = *bytes.get(64).ok_or(GrvtSignError::InvalidSignatureFormat)?;
    let v = match v_raw {
        0 | 27 => 27,
        1 | 28 => 28,
        _ => return Err(GrvtSignError::InvalidSignatureV),
    };
    Ok(GrvtSignatureVrs {
        r: format!("0x{}", hex::encode(r_slice)),
        s: format!("0x{}", hex::encode(s_slice)),
        v,
    })
}

fn is_hex32(value: &str) -> bool {
    let Some(body) = value.strip_prefix("0x") else {
        return false;
    };
    body.len() == 64 && body.bytes().all(|b| b.is_ascii_hexdigit())
}
