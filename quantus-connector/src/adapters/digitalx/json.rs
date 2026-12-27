//! Strict recursive JSON parser rejecting duplicate object keys at every nesting depth.
use std::collections::BTreeSet;

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StrictJsonError {
    DuplicateKey,
    InvalidJson,
}

/// Parses UTF-8 JSON bytes while rejecting duplicate object keys and trailing bytes.
pub(crate) fn parse_strict_json(raw: &[u8]) -> Result<Value, StrictJsonError> {
    let text = std::str::from_utf8(raw).map_err(|_| StrictJsonError::InvalidJson)?;
    let bytes = text.as_bytes();
    let mut pos = 0usize;
    skip_ws(bytes, &mut pos);
    scan_value(bytes, &mut pos, 0)?;
    skip_ws(bytes, &mut pos);
    if pos != bytes.len() {
        return Err(StrictJsonError::InvalidJson);
    }
    serde_json::from_str(text).map_err(|_| StrictJsonError::InvalidJson)
}

const MAX_JSON_DEPTH: usize = 64;

fn skip_ws(bytes: &[u8], pos: &mut usize) {
    while let Some(b) = bytes.get(*pos) {
        if matches!(*b, b' ' | b'\t' | b'\r' | b'\n') {
            *pos = pos.saturating_add(1);
        } else {
            break;
        }
    }
}

fn scan_string(bytes: &[u8], pos: &mut usize) -> Result<String, StrictJsonError> {
    if bytes.get(*pos) != Some(&b'"') {
        return Err(StrictJsonError::InvalidJson);
    }
    let start = *pos;
    *pos = pos.saturating_add(1);
    while let Some(b) = bytes.get(*pos) {
        match *b {
            b'"' => {
                *pos = pos.saturating_add(1);
                let slice = bytes.get(start..*pos).ok_or(StrictJsonError::InvalidJson)?;
                let raw = std::str::from_utf8(slice).map_err(|_| StrictJsonError::InvalidJson)?;
                return serde_json::from_str::<String>(raw)
                    .map_err(|_| StrictJsonError::InvalidJson);
            }
            b'\\' => {
                let next = pos.checked_add(1).ok_or(StrictJsonError::InvalidJson)?;
                if bytes.get(next).is_none() {
                    return Err(StrictJsonError::InvalidJson);
                }
                *pos = pos.saturating_add(2);
            }
            0x00..=0x1f => return Err(StrictJsonError::InvalidJson),
            _ => *pos = pos.saturating_add(1),
        }
    }
    Err(StrictJsonError::InvalidJson)
}

fn scan_value(bytes: &[u8], pos: &mut usize, depth: usize) -> Result<(), StrictJsonError> {
    if depth > MAX_JSON_DEPTH {
        return Err(StrictJsonError::InvalidJson);
    }
    skip_ws(bytes, pos);
    match bytes.get(*pos).copied() {
        Some(b'{') => scan_object(bytes, pos, depth.saturating_add(1)),
        Some(b'[') => scan_array(bytes, pos, depth.saturating_add(1)),
        Some(b'"') => scan_string(bytes, pos).map(|_| ()),
        Some(b't') => expect_lit(bytes, pos, b"true"),
        Some(b'f') => expect_lit(bytes, pos, b"false"),
        Some(b'n') => expect_lit(bytes, pos, b"null"),
        Some(b'-' | b'0'..=b'9') => scan_number(bytes, pos),
        Some(_) | None => Err(StrictJsonError::InvalidJson),
    }
}

fn scan_object(bytes: &[u8], pos: &mut usize, depth: usize) -> Result<(), StrictJsonError> {
    *pos = pos.saturating_add(1);
    skip_ws(bytes, pos);
    if bytes.get(*pos) == Some(&b'}') {
        *pos = pos.saturating_add(1);
        return Ok(());
    }
    let mut keys = BTreeSet::new();
    loop {
        skip_ws(bytes, pos);
        let key = scan_string(bytes, pos)?;
        if !keys.insert(key) {
            return Err(StrictJsonError::DuplicateKey);
        }
        skip_ws(bytes, pos);
        if bytes.get(*pos) != Some(&b':') {
            return Err(StrictJsonError::InvalidJson);
        }
        *pos = pos.saturating_add(1);
        scan_value(bytes, pos, depth)?;
        skip_ws(bytes, pos);
        match bytes.get(*pos).copied() {
            Some(b',') => *pos = pos.saturating_add(1),
            Some(b'}') => {
                *pos = pos.saturating_add(1);
                return Ok(());
            }
            Some(_) | None => return Err(StrictJsonError::InvalidJson),
        }
    }
}

fn scan_array(bytes: &[u8], pos: &mut usize, depth: usize) -> Result<(), StrictJsonError> {
    *pos = pos.saturating_add(1);
    skip_ws(bytes, pos);
    if bytes.get(*pos) == Some(&b']') {
        *pos = pos.saturating_add(1);
        return Ok(());
    }
    loop {
        scan_value(bytes, pos, depth)?;
        skip_ws(bytes, pos);
        match bytes.get(*pos).copied() {
            Some(b',') => *pos = pos.saturating_add(1),
            Some(b']') => {
                *pos = pos.saturating_add(1);
                return Ok(());
            }
            Some(_) | None => return Err(StrictJsonError::InvalidJson),
        }
    }
}

fn expect_lit(bytes: &[u8], pos: &mut usize, lit: &[u8]) -> Result<(), StrictJsonError> {
    let end = pos
        .checked_add(lit.len())
        .ok_or(StrictJsonError::InvalidJson)?;
    if bytes.get(*pos..end) == Some(lit) {
        *pos = end;
        Ok(())
    } else {
        Err(StrictJsonError::InvalidJson)
    }
}

fn scan_number(bytes: &[u8], pos: &mut usize) -> Result<(), StrictJsonError> {
    if bytes.get(*pos) == Some(&b'-') {
        *pos = pos.saturating_add(1);
    }
    let start = *pos;
    while bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
        *pos = pos.saturating_add(1);
    }
    if *pos == start {
        return Err(StrictJsonError::InvalidJson);
    }
    if bytes.get(*pos) == Some(&b'.') {
        *pos = pos.saturating_add(1);
        let frac = *pos;
        while bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
            *pos = pos.saturating_add(1);
        }
        if *pos == frac {
            return Err(StrictJsonError::InvalidJson);
        }
    }
    if matches!(bytes.get(*pos), Some(b'e' | b'E')) {
        *pos = pos.saturating_add(1);
        if matches!(bytes.get(*pos), Some(b'+' | b'-')) {
            *pos = pos.saturating_add(1);
        }
        let exp = *pos;
        while bytes.get(*pos).is_some_and(u8::is_ascii_digit) {
            *pos = pos.saturating_add(1);
        }
        if *pos == exp {
            return Err(StrictJsonError::InvalidJson);
        }
    }
    Ok(())
}
