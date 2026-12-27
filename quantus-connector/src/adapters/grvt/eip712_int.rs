//! EIP-712 fixed-width Solidity integer (`uint8..=uint256`, `int8..=int256`) encoding helpers.
use serde_json::Value;

use crate::adapters::grvt::signing::GrvtSignError;

const MAX_HEX_U256_CHARS: usize = 64;

pub(crate) fn parse_uint_bits(name: &str) -> Option<u16> {
    parse_int_width(name.strip_prefix("uint")?)
}

pub(crate) fn parse_int_bits(name: &str) -> Option<u16> {
    parse_int_width(name.strip_prefix("int")?)
}

fn parse_int_width(suffix: &str) -> Option<u16> {
    if suffix.is_empty() || suffix.starts_with('0') || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let bits = suffix.parse::<u16>().ok()?;
    ((8..=256).contains(&bits) && bits.is_multiple_of(8)).then_some(bits)
}

pub(crate) fn encode_uint(bits: u16, value: &Value) -> Result<[u8; 32], GrvtSignError> {
    let bytes = match value {
        Value::Number(num) => u64_to_be32(
            num.as_u64()
                .ok_or(GrvtSignError::InvalidTypedData("invalid_uint_value"))?,
        ),
        Value::String(text) => match text.strip_prefix("0x") {
            Some(hex_body) => parse_hex_u256(hex_body)?,
            None => parse_decimal_u256(text)?,
        },
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => {
            return Err(GrvtSignError::InvalidTypedData("invalid_uint_value"));
        }
    };
    let prefix_len = 32_usize
        .checked_sub(usize::from(bits / 8))
        .ok_or(GrvtSignError::InvalidTypedData("unsupported_type"))?;
    let prefix = bytes
        .get(..prefix_len)
        .ok_or(GrvtSignError::InvalidTypedData("uint_overflow"))?;
    if prefix.iter().any(|&b| b != 0) {
        return Err(GrvtSignError::InvalidTypedData("uint_overflow"));
    }
    Ok(bytes)
}

pub(crate) fn encode_int(bits: u16, value: &Value) -> Result<[u8; 32], GrvtSignError> {
    let prefix_len = 32_usize
        .checked_sub(usize::from(bits / 8))
        .ok_or(GrvtSignError::InvalidTypedData("unsupported_type"))?;
    match value {
        Value::Number(num) => encode_int_number(num, prefix_len),
        Value::String(text) => encode_int_string(text, prefix_len),
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => {
            Err(GrvtSignError::InvalidTypedData("invalid_int_value"))
        }
    }
}

fn encode_int_number(
    num: &serde_json::Number,
    prefix_len: usize,
) -> Result<[u8; 32], GrvtSignError> {
    if let Some(signed) = num.as_i64() {
        let mut out = if signed < 0 {
            [0xff_u8; 32]
        } else {
            [0_u8; 32]
        };
        if let Some(tail) = out.get_mut(24..32) {
            tail.copy_from_slice(&signed.to_be_bytes());
        }
        check_signed_bounds(&out, prefix_len, signed < 0)?;
        return Ok(out);
    }
    if let Some(unsigned) = num.as_u64() {
        let out = u64_to_be32(unsigned);
        check_signed_bounds(&out, prefix_len, false)?;
        return Ok(out);
    }
    Err(GrvtSignError::InvalidTypedData("invalid_int_value"))
}

fn encode_int_string(text: &str, prefix_len: usize) -> Result<[u8; 32], GrvtSignError> {
    if let Some(mag_str) = text.strip_prefix('-') {
        let mag = parse_decimal_u256(mag_str)?;
        if mag == [0_u8; 32] {
            return Ok([0_u8; 32]);
        }
        check_neg_magnitude_bounds(&mag, prefix_len)?;
        return Ok(twos_complement_neg(mag));
    }
    let mag = parse_decimal_u256(text)?;
    check_signed_bounds(&mag, prefix_len, false)?;
    Ok(mag)
}

fn check_signed_bounds(
    bytes: &[u8; 32],
    prefix_len: usize,
    is_negative: bool,
) -> Result<(), GrvtSignError> {
    let expected = if is_negative { 0xff_u8 } else { 0x00_u8 };
    let prefix = bytes
        .get(..prefix_len)
        .ok_or(GrvtSignError::InvalidTypedData("int_overflow"))?;
    if prefix.iter().any(|&b| b != expected) {
        return Err(GrvtSignError::InvalidTypedData("int_overflow"));
    }
    let msb = *bytes
        .get(prefix_len)
        .ok_or(GrvtSignError::InvalidTypedData("int_overflow"))?;
    if ((msb & 0x80) != 0) != is_negative {
        return Err(GrvtSignError::InvalidTypedData("int_overflow"));
    }
    Ok(())
}

fn check_neg_magnitude_bounds(mag: &[u8; 32], prefix_len: usize) -> Result<(), GrvtSignError> {
    let prefix = mag
        .get(..prefix_len)
        .ok_or(GrvtSignError::InvalidTypedData("int_overflow"))?;
    if prefix.iter().any(|&b| b != 0) {
        return Err(GrvtSignError::InvalidTypedData("int_overflow"));
    }
    let msb = *mag
        .get(prefix_len)
        .ok_or(GrvtSignError::InvalidTypedData("int_overflow"))?;
    if msb > 0x80 {
        return Err(GrvtSignError::InvalidTypedData("int_overflow"));
    }
    if msb == 0x80 {
        let rest = mag
            .get(prefix_len + 1..)
            .ok_or(GrvtSignError::InvalidTypedData("int_overflow"))?;
        if rest.iter().any(|&b| b != 0) {
            return Err(GrvtSignError::InvalidTypedData("int_overflow"));
        }
    }
    Ok(())
}

fn parse_decimal_u256(text: &str) -> Result<[u8; 32], GrvtSignError> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(GrvtSignError::InvalidTypedData("invalid_integer_string"));
    }
    let mut acc = [0_u8; 32];
    for byte in text.bytes() {
        let mut carry = u16::from(byte - b'0');
        for slot in acc.iter_mut().rev() {
            let prod = u16::from(*slot) * 10 + carry;
            let [high, low] = prod.to_be_bytes();
            *slot = low;
            carry = u16::from(high);
        }
        if carry != 0 {
            return Err(GrvtSignError::InvalidTypedData("uint_overflow"));
        }
    }
    Ok(acc)
}

fn parse_hex_u256(body: &str) -> Result<[u8; 32], GrvtSignError> {
    if body.is_empty()
        || body.len() > MAX_HEX_U256_CHARS
        || !body.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(GrvtSignError::InvalidTypedData("invalid_uint_hex"));
    }
    let normalized = if !body.len().is_multiple_of(2) {
        format!("0{body}")
    } else {
        body.to_owned()
    };
    let decoded =
        hex::decode(normalized).map_err(|_| GrvtSignError::InvalidTypedData("invalid_uint_hex"))?;
    let mut out = [0_u8; 32];
    let start = 32_usize
        .checked_sub(decoded.len())
        .ok_or(GrvtSignError::InvalidTypedData("uint_overflow"))?;
    out.get_mut(start..32)
        .ok_or(GrvtSignError::InvalidTypedData("uint_overflow"))?
        .copy_from_slice(&decoded);
    Ok(out)
}

fn u64_to_be32(value: u64) -> [u8; 32] {
    let mut out = [0_u8; 32];
    if let Some(tail) = out.get_mut(24..32) {
        tail.copy_from_slice(&value.to_be_bytes());
    }
    out
}

fn twos_complement_neg(mag: [u8; 32]) -> [u8; 32] {
    let mut out = [0_u8; 32];
    let mut carry = 1_u16;
    for (dst, src) in out.iter_mut().rev().zip(mag.iter().rev()) {
        let sum = u16::from(!*src) + carry;
        let [high, low] = sum.to_be_bytes();
        *dst = low;
        carry = u16::from(high);
    }
    out
}
