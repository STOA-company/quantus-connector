//! Minimal, deterministic pure-Rust MessagePack encoder (zero external crates) matching
//! Python `msgpack.packb` byte-for-byte for Hyperliquid L1 action hashing.
use crate::adapters::hyperliquid::errors::HlError;

/// Deterministic insertion-order MessagePack AST value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HlMsgpackValue {
    Nil,
    Bool(bool),
    Uint(u64),
    Int(i64),
    Str(String),
    Bin(Vec<u8>),
    Array(Vec<HlMsgpackValue>),
    Map(Vec<(String, HlMsgpackValue)>),
}

impl HlMsgpackValue {
    pub fn str_val(s: impl Into<String>) -> Self {
        Self::Str(s.into())
    }

    pub fn map(entries: Vec<(impl Into<String>, HlMsgpackValue)>) -> Self {
        Self::Map(entries.into_iter().map(|(k, v)| (k.into(), v)).collect())
    }
}

/// Encodes a [`HlMsgpackValue`] into canonical MessagePack bytes matching `msgpack.packb`.
pub fn hl_msgpack_encode(value: &HlMsgpackValue) -> Result<Vec<u8>, HlError> {
    let mut out = Vec::new();
    encode_into(value, &mut out)?;
    Ok(out)
}

fn encode_into(value: &HlMsgpackValue, out: &mut Vec<u8>) -> Result<(), HlError> {
    match value {
        HlMsgpackValue::Nil => out.push(0xc0),
        HlMsgpackValue::Bool(false) => out.push(0xc2),
        HlMsgpackValue::Bool(true) => out.push(0xc3),
        HlMsgpackValue::Uint(n) => encode_uint(*n, out),
        HlMsgpackValue::Int(n) => encode_int(*n, out),
        HlMsgpackValue::Str(s) => encode_str(s, out)?,
        HlMsgpackValue::Bin(b) => encode_bin(b, out)?,
        HlMsgpackValue::Array(items) => encode_array(items, out)?,
        HlMsgpackValue::Map(entries) => encode_map(entries, out)?,
    }
    Ok(())
}

fn encode_uint(n: u64, out: &mut Vec<u8>) {
    if let Ok(small) = u8::try_from(n) {
        if small <= 0x7f {
            out.push(small);
        } else {
            out.push(0xcc);
            out.push(small);
        }
    } else if let Ok(v16) = u16::try_from(n) {
        out.push(0xcd);
        out.extend_from_slice(&v16.to_be_bytes());
    } else if let Ok(v32) = u32::try_from(n) {
        out.push(0xce);
        out.extend_from_slice(&v32.to_be_bytes());
    } else {
        out.push(0xcf);
        out.extend_from_slice(&n.to_be_bytes());
    }
}

fn encode_int(n: i64, out: &mut Vec<u8>) {
    if let Ok(u) = u64::try_from(n) {
        encode_uint(u, out);
        return;
    }
    if let Ok(v8) = i8::try_from(n) {
        let byte = u8::from_be_bytes(v8.to_be_bytes());
        if v8 >= -32 {
            out.push(byte);
        } else {
            out.push(0xd0);
            out.push(byte);
        }
    } else if let Ok(v16) = i16::try_from(n) {
        out.push(0xd1);
        out.extend_from_slice(&v16.to_be_bytes());
    } else if let Ok(v32) = i32::try_from(n) {
        out.push(0xd2);
        out.extend_from_slice(&v32.to_be_bytes());
    } else {
        out.push(0xd3);
        out.extend_from_slice(&n.to_be_bytes());
    }
}

fn encode_str(s: &str, out: &mut Vec<u8>) -> Result<(), HlError> {
    let bytes = s.as_bytes();
    let len = bytes.len();
    if let Ok(small) = u8::try_from(len) {
        if small <= 31 {
            out.push(0xa0 | small);
        } else {
            out.push(0xd9);
            out.push(small);
        }
    } else if let Ok(v16) = u16::try_from(len) {
        out.push(0xda);
        out.extend_from_slice(&v16.to_be_bytes());
    } else if let Ok(v32) = u32::try_from(len) {
        out.push(0xdb);
        out.extend_from_slice(&v32.to_be_bytes());
    } else {
        return Err(HlError::signature("hl_msgpack_str_too_long"));
    }
    out.extend_from_slice(bytes);
    Ok(())
}

fn encode_bin(bytes: &[u8], out: &mut Vec<u8>) -> Result<(), HlError> {
    let len = bytes.len();
    if let Ok(small) = u8::try_from(len) {
        out.push(0xc4);
        out.push(small);
    } else if let Ok(v16) = u16::try_from(len) {
        out.push(0xc5);
        out.extend_from_slice(&v16.to_be_bytes());
    } else if let Ok(v32) = u32::try_from(len) {
        out.push(0xc6);
        out.extend_from_slice(&v32.to_be_bytes());
    } else {
        return Err(HlError::signature("hl_msgpack_bin_too_long"));
    }
    out.extend_from_slice(bytes);
    Ok(())
}

fn encode_array(items: &[HlMsgpackValue], out: &mut Vec<u8>) -> Result<(), HlError> {
    let len = items.len();
    if let Ok(small) = u8::try_from(len) {
        if small <= 15 {
            out.push(0x90 | small);
        } else {
            out.push(0xdc);
            out.extend_from_slice(&u16::from(small).to_be_bytes());
        }
    } else if let Ok(v16) = u16::try_from(len) {
        out.push(0xdc);
        out.extend_from_slice(&v16.to_be_bytes());
    } else if let Ok(v32) = u32::try_from(len) {
        out.push(0xdd);
        out.extend_from_slice(&v32.to_be_bytes());
    } else {
        return Err(HlError::signature("hl_msgpack_array_too_long"));
    }
    for item in items {
        encode_into(item, out)?;
    }
    Ok(())
}

fn encode_map(entries: &[(String, HlMsgpackValue)], out: &mut Vec<u8>) -> Result<(), HlError> {
    let len = entries.len();
    if let Ok(small) = u8::try_from(len) {
        if small <= 15 {
            out.push(0x80 | small);
        } else {
            out.push(0xde);
            out.extend_from_slice(&u16::from(small).to_be_bytes());
        }
    } else if let Ok(v16) = u16::try_from(len) {
        out.push(0xde);
        out.extend_from_slice(&v16.to_be_bytes());
    } else if let Ok(v32) = u32::try_from(len) {
        out.push(0xdf);
        out.extend_from_slice(&v32.to_be_bytes());
    } else {
        return Err(HlError::signature("hl_msgpack_map_too_long"));
    }
    for (k, v) in entries {
        encode_str(k, out)?;
        encode_into(v, out)?;
    }
    Ok(())
}
