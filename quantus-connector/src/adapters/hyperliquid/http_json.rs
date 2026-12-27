//! Strict JSON parser that rejects duplicate object keys at any nesting depth.
//!
//! Reuses the crate-wide byte-level RFC 8259 duplicate-key scanner (zero floating-point types)
//! before decoding via `serde_json::from_slice` so Hyperliquid responses can never smuggle a
//! shadow duplicate key (for example two `"statuses"` or `"response"` fields).

use serde_json::Value;

use crate::adapters::kis::json::{validate_json_object_reject_duplicate_keys, StrictJsonError};

/// Parses a JSON byte slice and fails closed if any JSON object at any nesting depth contains
/// duplicate keys.
pub(crate) fn parse_unique_json_slice(body: &[u8]) -> Result<Value, &'static str> {
    let mut wrapped = Vec::with_capacity(body.len().saturating_add(6));
    wrapped.extend_from_slice(b"{\"v\":");
    wrapped.extend_from_slice(body);
    wrapped.extend_from_slice(b"}");
    match validate_json_object_reject_duplicate_keys(&wrapped) {
        Ok(()) => {}
        Err(StrictJsonError::DuplicateKey) => return Err("hl_duplicate_json_key"),
        Err(StrictJsonError::InvalidJson | StrictJsonError::NonObject) => {
            return Err("hl_invalid_json");
        }
    }
    serde_json::from_slice::<Value>(body).map_err(|_| "hl_invalid_json")
}
