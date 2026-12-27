//! Byte-level RFC 8259 JSON duplicate-key validator using zero floating-point types.
use std::collections::BTreeSet;

const MAX_JSON_DEPTH: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StrictJsonError {
    DuplicateKey,
    InvalidJson,
    NonObject,
}

/// Validates that `body` is a single RFC 8259 JSON object with no duplicate object keys at any
/// nesting depth. Numeric tokens (integers, decimals, exponents) are validated at byte level
/// without using floating-point types; object keys are decoded through `serde_json` so Unicode
/// and escape sequences match downstream `serde_json::Value` map keys identically.
pub(crate) fn validate_json_object_reject_duplicate_keys(
    body: &[u8],
) -> Result<(), StrictJsonError> {
    if std::str::from_utf8(body).is_err() {
        return Err(StrictJsonError::InvalidJson);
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
        return Err(StrictJsonError::InvalidJson);
    }
    if !root_is_object {
        return Err(StrictJsonError::NonObject);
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

    fn scan_value(&mut self, depth: usize) -> Result<(), StrictJsonError> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.scan_object(depth),
            Some(b'[') => self.scan_array(depth),
            Some(b'"') => self.scan_string_value(),
            Some(b't') => self.expect_literal(b"true"),
            Some(b'f') => self.expect_literal(b"false"),
            Some(b'n') => self.expect_literal(b"null"),
            Some(b'-' | b'0'..=b'9') => self.scan_number(),
            None | Some(_) => Err(StrictJsonError::InvalidJson),
        }
    }

    fn scan_object(&mut self, depth: usize) -> Result<(), StrictJsonError> {
        if depth >= MAX_JSON_DEPTH {
            return Err(StrictJsonError::InvalidJson);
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
                return Err(StrictJsonError::InvalidJson);
            }
            let key = self.scan_key_string()?;
            if !seen.insert(key) {
                return Err(StrictJsonError::DuplicateKey);
            }
            self.skip_ws();
            if self.bump() != Some(b':') {
                return Err(StrictJsonError::InvalidJson);
            }
            self.scan_value(depth + 1)?;
            self.skip_ws();
            match self.bump() {
                Some(b',') => {}
                Some(b'}') => return Ok(()),
                None | Some(_) => return Err(StrictJsonError::InvalidJson),
            }
        }
    }

    fn scan_array(&mut self, depth: usize) -> Result<(), StrictJsonError> {
        if depth >= MAX_JSON_DEPTH {
            return Err(StrictJsonError::InvalidJson);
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
                None | Some(_) => return Err(StrictJsonError::InvalidJson),
            }
        }
    }

    fn scan_raw_string_slice(&mut self) -> Result<&'a [u8], StrictJsonError> {
        let start = self.pos;
        if self.bump() != Some(b'"') {
            return Err(StrictJsonError::InvalidJson);
        }
        loop {
            match self.bump() {
                Some(b'"') => {
                    return self
                        .bytes
                        .get(start..self.pos)
                        .ok_or(StrictJsonError::InvalidJson);
                }
                Some(b'\\') => {
                    if self.bump().is_none() {
                        return Err(StrictJsonError::InvalidJson);
                    }
                }
                Some(0x00..=0x1f) | None => return Err(StrictJsonError::InvalidJson),
                Some(_) => {}
            }
        }
    }

    fn scan_key_string(&mut self) -> Result<String, StrictJsonError> {
        let raw = self.scan_raw_string_slice()?;
        serde_json::from_slice::<String>(raw).map_err(|_| StrictJsonError::InvalidJson)
    }

    fn scan_string_value(&mut self) -> Result<(), StrictJsonError> {
        self.scan_key_string().map(|_| ())
    }

    fn expect_literal(&mut self, literal: &[u8]) -> Result<(), StrictJsonError> {
        let end = self
            .pos
            .checked_add(literal.len())
            .ok_or(StrictJsonError::InvalidJson)?;
        if self.bytes.get(self.pos..end) != Some(literal) {
            return Err(StrictJsonError::InvalidJson);
        }
        self.pos = end;
        Ok(())
    }

    fn scan_number(&mut self) -> Result<(), StrictJsonError> {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.bump() {
            Some(b'0') => {
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(StrictJsonError::InvalidJson);
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            None | Some(_) => return Err(StrictJsonError::InvalidJson),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.bump(), Some(b'0'..=b'9')) {
                return Err(StrictJsonError::InvalidJson);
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
                return Err(StrictJsonError::InvalidJson);
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{validate_json_object_reject_duplicate_keys, StrictJsonError};

    #[test]
    fn accepts_decimal_and_exponent_numbers_and_rejects_duplicates_and_malformed_json() {
        assert_eq!(
            validate_json_object_reject_duplicate_keys(
                br#"{"rt_cd":"0","extra_ratio":1.25,"neg":-0.5,"sci":1.5e-3,"big":2E+4,"zero":0,"arr":[1.25,-0.0,true,false,null,"ok\"\\"]}"#
            ),
            Ok(())
        );
        assert_eq!(
            validate_json_object_reject_duplicate_keys(
                br#"{"extra_ratio":1.25,"rt_cd":"1","rt_\u0063d":"0"}"#
            ),
            Err(StrictJsonError::DuplicateKey)
        );
        assert_eq!(
            validate_json_object_reject_duplicate_keys(
                br#"{"output2":[{"extra":1.25,"a":"1","a":"2"}]}"#
            ),
            Err(StrictJsonError::DuplicateKey)
        );
        assert_eq!(
            validate_json_object_reject_duplicate_keys(br#"[1.25]"#),
            Err(StrictJsonError::NonObject)
        );
        for bad in [
            br#"{"a":01}"#.as_slice(),
            br#"{"a":1.}"#.as_slice(),
            br#"{"a":1e+}"#.as_slice(),
            br#"{"a":+1}"#.as_slice(),
            br#"{"a":"\uD800"}"#.as_slice(),
            br#"{"a":1.25} trailing"#.as_slice(),
        ] {
            assert_eq!(
                validate_json_object_reject_duplicate_keys(bad),
                Err(StrictJsonError::InvalidJson)
            );
        }
    }
}
