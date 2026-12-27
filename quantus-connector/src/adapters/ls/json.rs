//! Byte-level RFC 8259 JSON duplicate-key validator and parser using zero floating-point types.
use std::collections::BTreeSet;

use serde_json::{Map, Value};

const MAX_JSON_DEPTH: usize = 128;

/// Parses raw JSON bytes into a top-level object, rejecting duplicate keys at every nesting depth.
pub(crate) fn parse_json_reject_duplicate_keys(body: &[u8]) -> Result<Map<String, Value>, String> {
    validate_json_object_reject_duplicate_keys(body)?;
    let value: Value = serde_json::from_slice(body).map_err(|_| "ls_invalid_json".to_owned())?;
    match value {
        Value::Object(map) => Ok(map),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_) => {
            Err("ls_non_object_json".to_owned())
        }
    }
}

fn validate_json_object_reject_duplicate_keys(body: &[u8]) -> Result<(), String> {
    if std::str::from_utf8(body).is_err() {
        return Err("ls_invalid_json".to_owned());
    }
    let mut scanner = JsonDupScanner {
        bytes: body,
        pos: 0,
    };
    scanner.skip_ws();
    let root_is_object = scanner.peek() == Some(b'{');
    scanner.scan_value(0)?;
    scanner.skip_ws();
    if scanner.pos != scanner.bytes.len() {
        return Err("ls_invalid_json".to_owned());
    }
    if !root_is_object {
        return Err("ls_non_object_json".to_owned());
    }
    Ok(())
}

struct JsonDupScanner<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonDupScanner<'a> {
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

    fn scan_value(&mut self, depth: usize) -> Result<(), String> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.scan_object(depth),
            Some(b'[') => self.scan_array(depth),
            Some(b'"') => self.scan_string_value(),
            Some(b't') => self.expect_literal(b"true"),
            Some(b'f') => self.expect_literal(b"false"),
            Some(b'n') => self.expect_literal(b"null"),
            Some(b'-' | b'0'..=b'9') => self.scan_number(),
            None | Some(_) => Err("ls_invalid_json".to_owned()),
        }
    }

    fn scan_object(&mut self, depth: usize) -> Result<(), String> {
        if depth >= MAX_JSON_DEPTH {
            return Err("ls_invalid_json".to_owned());
        }
        self.pos += 1;
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(());
        }
        let mut seen = BTreeSet::new();
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err("ls_invalid_json".to_owned());
            }
            let key = self.scan_key_string()?;
            if !seen.insert(key) {
                return Err("ls_duplicate_json_key".to_owned());
            }
            self.skip_ws();
            if self.bump() != Some(b':') {
                return Err("ls_invalid_json".to_owned());
            }
            self.scan_value(depth + 1)?;
            self.skip_ws();
            match self.bump() {
                Some(b',') => {}
                Some(b'}') => return Ok(()),
                None | Some(_) => return Err("ls_invalid_json".to_owned()),
            }
        }
    }

    fn scan_array(&mut self, depth: usize) -> Result<(), String> {
        if depth >= MAX_JSON_DEPTH {
            return Err("ls_invalid_json".to_owned());
        }
        self.pos += 1;
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(());
        }
        loop {
            self.scan_value(depth + 1)?;
            self.skip_ws();
            match self.bump() {
                Some(b',') => {}
                Some(b']') => return Ok(()),
                None | Some(_) => return Err("ls_invalid_json".to_owned()),
            }
        }
    }

    fn scan_raw_string_slice(&mut self) -> Result<&'a [u8], String> {
        let start = self.pos;
        if self.bump() != Some(b'"') {
            return Err("ls_invalid_json".to_owned());
        }
        loop {
            match self.bump() {
                Some(b'"') => {
                    return self
                        .bytes
                        .get(start..self.pos)
                        .ok_or_else(|| "ls_invalid_json".to_owned());
                }
                Some(b'\\') => {
                    if self.bump().is_none() {
                        return Err("ls_invalid_json".to_owned());
                    }
                }
                Some(0x00..=0x1f) | None => return Err("ls_invalid_json".to_owned()),
                Some(_) => {}
            }
        }
    }

    fn scan_key_string(&mut self) -> Result<String, String> {
        let raw = self.scan_raw_string_slice()?;
        serde_json::from_slice::<String>(raw).map_err(|_| "ls_invalid_json".to_owned())
    }

    fn scan_string_value(&mut self) -> Result<(), String> {
        self.scan_key_string().map(|_| ())
    }

    fn expect_literal(&mut self, literal: &[u8]) -> Result<(), String> {
        let end = self
            .pos
            .checked_add(literal.len())
            .ok_or_else(|| "ls_invalid_json".to_owned())?;
        if self.bytes.get(self.pos..end) != Some(literal) {
            return Err("ls_invalid_json".to_owned());
        }
        self.pos = end;
        Ok(())
    }

    fn scan_number(&mut self) -> Result<(), String> {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.bump() {
            Some(b'0') => {
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err("ls_invalid_json".to_owned());
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            None | Some(_) => return Err("ls_invalid_json".to_owned()),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.bump(), Some(b'0'..=b'9')) {
                return Err("ls_invalid_json".to_owned());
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
                return Err("ls_invalid_json".to_owned());
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(())
    }
}
