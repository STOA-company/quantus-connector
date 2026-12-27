//! Strict RFC 8259 JSON parser rejecting duplicate keys at every depth with lossless numeric tokens.
use std::collections::BTreeMap;

const MAX_JSON_DEPTH: usize = 128;

/// Lossless JSON value preserving raw RFC 8259 numeric tokens without `serde_json::Value` or floats.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) enum NhJson {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<NhJson>),
    Object(NhJsonObject),
}

/// Ordered map of decoded JSON object fields with duplicate keys rejected during parsing.
pub(crate) type NhJsonObject = BTreeMap<String, NhJson>;

impl NhJson {
    pub(crate) fn as_u64(&self) -> Option<u64> {
        let Self::Number(token) = self else {
            return None;
        };
        token.parse().ok()
    }

    pub(crate) fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(text) => Some(text.as_str()),
            Self::Null | Self::Bool(_) | Self::Number(_) | Self::Array(_) | Self::Object(_) => None,
        }
    }

    pub(crate) fn as_object(&self) -> Option<&NhJsonObject> {
        match self {
            Self::Object(map) => Some(map),
            Self::Null | Self::Bool(_) | Self::Number(_) | Self::String(_) | Self::Array(_) => None,
        }
    }

    pub(crate) fn is_object(&self) -> bool {
        matches!(self, Self::Object(_))
    }

    pub(crate) fn is_array(&self) -> bool {
        matches!(self, Self::Array(_))
    }

    pub(crate) fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }
}

/// Parses raw JSON bytes into a top-level [`NhJsonObject`], rejecting duplicate keys at every depth
/// while preserving raw numeric tokens verbatim (zero `serde_json::Value`, zero float conversion).
pub(crate) fn parse_json_reject_duplicate_keys(body: &[u8]) -> Result<NhJsonObject, String> {
    if std::str::from_utf8(body).is_err() {
        return Err("nh_invalid_json".to_owned());
    }
    let mut parser = NhJsonParser {
        bytes: body,
        pos: 0,
    };
    parser.skip_ws();
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err("nh_invalid_json".to_owned());
    }
    match value {
        NhJson::Object(map) => Ok(map),
        NhJson::Null
        | NhJson::Bool(_)
        | NhJson::Number(_)
        | NhJson::String(_)
        | NhJson::Array(_) => Err("nh_non_object_json".to_owned()),
    }
}

struct NhJsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> NhJsonParser<'a> {
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let byte = self.peek()?;
        self.pos += 1;
        Some(byte)
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn parse_value(&mut self, depth: usize) -> Result<NhJson, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(depth).map(NhJson::Object),
            Some(b'[') => self.parse_array(depth).map(NhJson::Array),
            Some(b'"') => self.parse_string().map(NhJson::String),
            Some(b't') => self.expect_literal(b"true").map(|()| NhJson::Bool(true)),
            Some(b'f') => self.expect_literal(b"false").map(|()| NhJson::Bool(false)),
            Some(b'n') => self.expect_literal(b"null").map(|()| NhJson::Null),
            Some(b'-' | b'0'..=b'9') => self.parse_number_token().map(NhJson::Number),
            None | Some(_) => Err("nh_invalid_json".to_owned()),
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<NhJsonObject, String> {
        if depth >= MAX_JSON_DEPTH {
            return Err("nh_invalid_json".to_owned());
        }
        self.pos += 1;
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(NhJsonObject::new());
        }
        let mut map = NhJsonObject::new();
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err("nh_invalid_json".to_owned());
            }
            let key = self.parse_string()?;
            if map.contains_key(&key) {
                return Err("nh_duplicate_json_key".to_owned());
            }
            self.skip_ws();
            if self.bump() != Some(b':') {
                return Err("nh_invalid_json".to_owned());
            }
            let val = self.parse_value(depth + 1)?;
            map.insert(key, val);
            self.skip_ws();
            match self.bump() {
                Some(b',') => {}
                Some(b'}') => return Ok(map),
                None | Some(_) => return Err("nh_invalid_json".to_owned()),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> Result<Vec<NhJson>, String> {
        if depth >= MAX_JSON_DEPTH {
            return Err("nh_invalid_json".to_owned());
        }
        self.pos += 1;
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(Vec::new());
        }
        let mut items = Vec::new();
        loop {
            items.push(self.parse_value(depth + 1)?);
            self.skip_ws();
            match self.bump() {
                Some(b',') => {}
                Some(b']') => return Ok(items),
                None | Some(_) => return Err("nh_invalid_json".to_owned()),
            }
        }
    }

    fn scan_raw_string_slice(&mut self) -> Result<&'a [u8], String> {
        let start = self.pos;
        if self.bump() != Some(b'"') {
            return Err("nh_invalid_json".to_owned());
        }
        loop {
            match self.bump() {
                Some(b'"') => {
                    return self
                        .bytes
                        .get(start..self.pos)
                        .ok_or_else(|| "nh_invalid_json".to_owned());
                }
                Some(b'\\') => {
                    if self.bump().is_none() {
                        return Err("nh_invalid_json".to_owned());
                    }
                }
                Some(0x00..=0x1f) | None => return Err("nh_invalid_json".to_owned()),
                Some(_) => {}
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        let raw = self.scan_raw_string_slice()?;
        serde_json::from_slice::<String>(raw).map_err(|_| "nh_invalid_json".to_owned())
    }

    fn expect_literal(&mut self, literal: &[u8]) -> Result<(), String> {
        let end = self
            .pos
            .checked_add(literal.len())
            .ok_or_else(|| "nh_invalid_json".to_owned())?;
        if self.bytes.get(self.pos..end) != Some(literal) {
            return Err("nh_invalid_json".to_owned());
        }
        self.pos = end;
        Ok(())
    }

    fn parse_number_token(&mut self) -> Result<String, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.bump() {
            Some(b'0') => {
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err("nh_invalid_json".to_owned());
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            None | Some(_) => return Err("nh_invalid_json".to_owned()),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.bump(), Some(b'0'..=b'9')) {
                return Err("nh_invalid_json".to_owned());
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.bump(), Some(b'0'..=b'9')) {
                return Err("nh_invalid_json".to_owned());
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let slice = self
            .bytes
            .get(start..self.pos)
            .ok_or_else(|| "nh_invalid_json".to_owned())?;
        std::str::from_utf8(slice)
            .map(str::to_owned)
            .map_err(|_| "nh_invalid_json".to_owned())
    }
}
