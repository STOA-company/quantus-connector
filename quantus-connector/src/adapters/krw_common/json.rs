//! Strict RFC 8259 JSON parser capturing numbers as exact raw ASCII strings (zero floats)
//! and recursively rejecting duplicate object keys at every nesting depth.
use std::collections::BTreeMap;

use rust_decimal::Decimal;

use crate::core::parse_strict_decimal;

const MAX_JSON_DEPTH: usize = 64;

/// Float-free JSON value where every JSON number keeps its exact wire representation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KrwJson {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<KrwJson>),
    Object(BTreeMap<String, KrwJson>),
}

impl KrwJson {
    pub fn as_object(&self) -> Option<&BTreeMap<String, KrwJson>> {
        match self {
            Self::Object(map) => Some(map),
            Self::Null | Self::Bool(_) | Self::Number(_) | Self::String(_) | Self::Array(_) => None,
        }
    }

    pub fn as_array(&self) -> Option<&[KrwJson]> {
        match self {
            Self::Array(items) => Some(items.as_slice()),
            Self::Null | Self::Bool(_) | Self::Number(_) | Self::String(_) | Self::Object(_) => {
                None
            }
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            Self::Null | Self::Bool(_) | Self::Number(_) | Self::Array(_) | Self::Object(_) => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            Self::Null | Self::Number(_) | Self::String(_) | Self::Array(_) | Self::Object(_) => {
                None
            }
        }
    }

    /// Returns a scalar string view for `String` or `Number` (used for symbolic/numeric codes).
    pub fn as_scalar_str(&self) -> Option<&str> {
        match self {
            Self::String(s) | Self::Number(s) => Some(s.as_str()),
            Self::Null | Self::Bool(_) | Self::Array(_) | Self::Object(_) => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Number(raw) | Self::String(raw) => raw.trim().parse::<i64>().ok(),
            Self::Null | Self::Bool(_) | Self::Array(_) | Self::Object(_) => None,
        }
    }

    pub fn as_decimal(&self) -> Option<Decimal> {
        match self {
            Self::Number(raw) | Self::String(raw) => parse_wire_decimal(raw),
            Self::Null | Self::Bool(_) | Self::Array(_) | Self::Object(_) => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&KrwJson> {
        self.as_object().and_then(|map| map.get(key))
    }
}

/// Parses an exact decimal wire string (plain or scientific notation such as `9e-05` or `1E-8`).
pub fn parse_wire_decimal(raw: &str) -> Option<Decimal> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    let Some((mantissa, _)) = trimmed.split_once(['e', 'E']) else {
        return parse_strict_decimal(trimmed);
    };
    // `from_scientific` rounds an over-long mantissa and accepts `1_000`; refuse both here.
    parse_strict_decimal(mantissa)?;
    Decimal::from_scientific(trimmed).ok()
}

/// Parses raw JSON bytes into [`KrwJson`], rejecting duplicate keys, trailing garbage, and excess depth.
pub fn parse_strict_krw_json(input: &[u8]) -> Result<KrwJson, String> {
    let mut parser = Parser { input, pos: 0 };
    parser.skip_ws();
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.input.len() {
        return Err("krw_invalid_json_trailing".to_owned());
    }
    Ok(value)
}

struct Parser<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }

    fn advance(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.pos = self.pos.checked_add(1)?;
        Some(byte)
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos = self.pos.saturating_add(1);
            } else {
                break;
            }
        }
    }

    fn expect_bytes(&mut self, expected: &[u8]) -> Result<(), String> {
        let end = self
            .pos
            .checked_add(expected.len())
            .ok_or_else(|| "krw_invalid_json".to_owned())?;
        let slice = self
            .input
            .get(self.pos..end)
            .ok_or_else(|| "krw_invalid_json".to_owned())?;
        if slice != expected {
            return Err("krw_invalid_json".to_owned());
        }
        self.pos = end;
        Ok(())
    }

    fn parse_value(&mut self, depth: usize) -> Result<KrwJson, String> {
        if depth > MAX_JSON_DEPTH {
            return Err("krw_json_depth_exceeded".to_owned());
        }
        self.skip_ws();
        match self.peek() {
            Some(b'n') => {
                self.expect_bytes(b"null")?;
                Ok(KrwJson::Null)
            }
            Some(b't') => {
                self.expect_bytes(b"true")?;
                Ok(KrwJson::Bool(true))
            }
            Some(b'f') => {
                self.expect_bytes(b"false")?;
                Ok(KrwJson::Bool(false))
            }
            Some(b'"') => self.parse_string().map(KrwJson::String),
            Some(b'[') => self.parse_array(depth),
            Some(b'{') => self.parse_object(depth),
            Some(b'-' | b'0'..=b'9') => self.parse_number().map(KrwJson::Number),
            Some(_) | None => Err("krw_invalid_json".to_owned()),
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        let start = self.pos;
        if self.advance() != Some(b'"') {
            return Err("krw_invalid_json".to_owned());
        }
        let mut escaped = false;
        while let Some(b) = self.advance() {
            if escaped {
                escaped = false;
                continue;
            }
            if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                let raw = self
                    .input
                    .get(start..self.pos)
                    .ok_or_else(|| "krw_invalid_json".to_owned())?;
                return serde_json::from_slice::<String>(raw)
                    .map_err(|_| "krw_invalid_json_string".to_owned());
            } else if b < 0x20 {
                return Err("krw_invalid_json_string".to_owned());
            }
        }
        Err("krw_invalid_json_unterminated_string".to_owned())
    }

    fn parse_number(&mut self) -> Result<String, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.advance();
        }
        match self.advance() {
            Some(b'0') => {
                if self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    return Err("krw_invalid_json_number".to_owned());
                }
            }
            Some(b'1'..=b'9') => self.consume_digits(),
            Some(_) | None => return Err("krw_invalid_json_number".to_owned()),
        }
        if self.peek() == Some(b'.') {
            self.advance();
            if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return Err("krw_invalid_json_number".to_owned());
            }
            self.consume_digits();
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.advance();
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.advance();
            }
            if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return Err("krw_invalid_json_number".to_owned());
            }
            self.consume_digits();
        }
        let raw = self
            .input
            .get(start..self.pos)
            .ok_or_else(|| "krw_invalid_json_number".to_owned())?;
        let text = std::str::from_utf8(raw).map_err(|_| "krw_invalid_json_number".to_owned())?;
        Ok(text.to_owned())
    }

    fn consume_digits(&mut self) {
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.pos = self.pos.saturating_add(1);
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<KrwJson, String> {
        self.advance();
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.advance();
            return Ok(KrwJson::Array(items));
        }
        loop {
            items.push(self.parse_value(depth.saturating_add(1))?);
            self.skip_ws();
            match self.advance() {
                Some(b',') => continue,
                Some(b']') => return Ok(KrwJson::Array(items)),
                Some(_) | None => return Err("krw_invalid_json_array".to_owned()),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<KrwJson, String> {
        self.advance();
        self.skip_ws();
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.advance();
            return Ok(KrwJson::Object(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.advance() != Some(b':') {
                return Err("krw_invalid_json_object".to_owned());
            }
            let value = self.parse_value(depth.saturating_add(1))?;
            if map.contains_key(&key) {
                return Err("krw_duplicate_json_key".to_owned());
            }
            map.insert(key, value);
            self.skip_ws();
            match self.advance() {
                Some(b',') => continue,
                Some(b'}') => return Ok(KrwJson::Object(map)),
                Some(_) | None => return Err("krw_invalid_json_object".to_owned()),
            }
        }
    }
}

/// Serializes an ordered slice of `(key, value)` string pairs into a compact JSON object,
/// preserving exact insertion order so Upbit/Bithumb `query_hash` matches the wire body field order.
pub(crate) fn serialize_ordered_string_object(pairs: &[(&str, &str)]) -> Result<String, String> {
    let mut out = String::from("{");
    for (idx, (key, value)) in pairs.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        let key_json =
            serde_json::to_string(key).map_err(|_| "krw_json_serialize_failed".to_owned())?;
        let val_json =
            serde_json::to_string(value).map_err(|_| "krw_json_serialize_failed".to_owned())?;
        out.push_str(&key_json);
        out.push(':');
        out.push_str(&val_json);
    }
    out.push('}');
    Ok(out)
}
