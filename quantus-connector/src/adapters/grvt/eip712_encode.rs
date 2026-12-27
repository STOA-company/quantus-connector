//! Low-level EIP-712 Solidity primitive value encoding and array type parsing via `sha3::Keccak256`.
use serde_json::Value;
use sha3::{Digest, Keccak256};

use crate::adapters::grvt::{
    eip712_int::{encode_int, encode_uint, parse_int_bits, parse_uint_bits},
    env::grvt_is_valid_address,
    signing::GrvtSignError,
};

/// Computes a 32-byte `Keccak-256` digest using `sha3`.
pub(crate) fn keccak256(bytes: &[u8]) -> [u8; 32] {
    Keccak256::digest(bytes).into()
}

/// Returns `true` when `name` is a supported Solidity primitive EIP-712 type.
pub(crate) fn is_solidity_primitive(name: &str) -> bool {
    matches!(name, "string" | "bytes" | "bool" | "address")
        || parse_uint_bits(name).is_some()
        || parse_int_bits(name).is_some()
        || parse_fixed_bytes_len(name).is_some()
}

/// Parses an array type suffix (`T[]` or `T[N]` with `N > 0`) from the rightmost bracket pair.
pub(crate) fn parse_array_type(
    type_name: &str,
) -> Result<Option<(&str, Option<usize>)>, GrvtSignError> {
    let Some(without_close) = type_name.strip_suffix(']') else {
        if type_name.contains('[') || type_name.contains(']') {
            return Err(GrvtSignError::InvalidTypedData("malformed_array_type"));
        }
        return Ok(None);
    };
    let Some((inner, len_str)) = without_close.rsplit_once('[') else {
        return Err(GrvtSignError::InvalidTypedData("malformed_array_type"));
    };
    if inner.is_empty() {
        return Err(GrvtSignError::InvalidTypedData("malformed_array_type"));
    }
    if len_str.is_empty() {
        return Ok(Some((inner, None)));
    }
    if len_str.starts_with('0') || !len_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(GrvtSignError::InvalidTypedData("invalid_array_length"));
    }
    let fixed_len = len_str
        .parse::<usize>()
        .ok()
        .filter(|&n| n > 0)
        .ok_or(GrvtSignError::InvalidTypedData("invalid_array_length"))?;
    Ok(Some((inner, Some(fixed_len))))
}

/// Strips all valid array suffixes (`[]` / `[N]`) and returns the underlying element type name.
pub(crate) fn strip_array_suffixes(mut type_name: &str) -> Result<&str, GrvtSignError> {
    while let Some((inner, _)) = parse_array_type(type_name)? {
        type_name = inner;
    }
    if type_name.is_empty() {
        return Err(GrvtSignError::InvalidTypedData("empty_type_name"));
    }
    Ok(type_name)
}

/// Encodes a Solidity primitive (`string`, `bytes`, `bool`, `address`, `uintN`, `intN`, `bytesN`).
pub(crate) fn encode_primitive(type_name: &str, value: &Value) -> Result<[u8; 32], GrvtSignError> {
    match type_name {
        "string" => encode_string(value),
        "bytes" => encode_dynamic_bytes(value),
        "bool" => encode_bool(value),
        "address" => encode_address(value),
        other => {
            if let Some(bits) = parse_uint_bits(other) {
                encode_uint(bits, value)
            } else if let Some(bits) = parse_int_bits(other) {
                encode_int(bits, value)
            } else if let Some(len) = parse_fixed_bytes_len(other) {
                encode_fixed_bytes(len, value)
            } else {
                Err(GrvtSignError::InvalidTypedData("unsupported_type"))
            }
        }
    }
}

fn parse_fixed_bytes_len(name: &str) -> Option<usize> {
    let suffix = name.strip_prefix("bytes")?;
    if suffix.is_empty() || suffix.starts_with('0') || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let len = suffix.parse::<usize>().ok()?;
    (1..=32).contains(&len).then_some(len)
}

fn encode_string(value: &Value) -> Result<[u8; 32], GrvtSignError> {
    let text = value
        .as_str()
        .ok_or(GrvtSignError::InvalidTypedData("expected_string"))?;
    Ok(keccak256(text.as_bytes()))
}

fn encode_dynamic_bytes(value: &Value) -> Result<[u8; 32], GrvtSignError> {
    let text = value
        .as_str()
        .ok_or(GrvtSignError::InvalidTypedData("expected_bytes_hex"))?;
    let body = text
        .strip_prefix("0x")
        .ok_or(GrvtSignError::InvalidTypedData("expected_bytes_hex"))?;
    if !body.len().is_multiple_of(2) || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(GrvtSignError::InvalidTypedData("invalid_bytes_hex"));
    }
    let decoded =
        hex::decode(body).map_err(|_| GrvtSignError::InvalidTypedData("invalid_bytes_hex"))?;
    Ok(keccak256(&decoded))
}

fn encode_fixed_bytes(len: usize, value: &Value) -> Result<[u8; 32], GrvtSignError> {
    let text = value
        .as_str()
        .ok_or(GrvtSignError::InvalidTypedData("expected_fixed_bytes_hex"))?;
    let body = text
        .strip_prefix("0x")
        .ok_or(GrvtSignError::InvalidTypedData("expected_fixed_bytes_hex"))?;
    if body.len() != len * 2 || !body.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(GrvtSignError::InvalidTypedData("invalid_fixed_bytes_len"));
    }
    let mut out = [0_u8; 32];
    let head = out
        .get_mut(..len)
        .ok_or(GrvtSignError::InvalidTypedData("invalid_fixed_bytes_len"))?;
    hex::decode_to_slice(body, head)
        .map_err(|_| GrvtSignError::InvalidTypedData("invalid_fixed_bytes_hex"))?;
    Ok(out)
}

fn encode_bool(value: &Value) -> Result<[u8; 32], GrvtSignError> {
    let flag = value
        .as_bool()
        .ok_or(GrvtSignError::InvalidTypedData("expected_bool"))?;
    let mut out = [0_u8; 32];
    if let Some(last) = out.last_mut() {
        *last = u8::from(flag);
    }
    Ok(out)
}

fn encode_address(value: &Value) -> Result<[u8; 32], GrvtSignError> {
    let text = value
        .as_str()
        .ok_or(GrvtSignError::InvalidTypedData("invalid_address"))?;
    if !grvt_is_valid_address(text) {
        return Err(GrvtSignError::InvalidTypedData("invalid_address"));
    }
    let body = text
        .strip_prefix("0x")
        .ok_or(GrvtSignError::InvalidTypedData("invalid_address"))?;
    let mut out = [0_u8; 32];
    let dst = out
        .get_mut(12..32)
        .ok_or(GrvtSignError::InvalidTypedData("invalid_address"))?;
    hex::decode_to_slice(body, dst)
        .map_err(|_| GrvtSignError::InvalidTypedData("invalid_address"))?;
    Ok(out)
}
