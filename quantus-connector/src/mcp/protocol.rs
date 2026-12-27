//! Strict JSON-RPC 2.0 / MCP wire framing, duplicate-key rejection, and response formatting.
use std::fmt;

use qb_types::time::UtcInstant;
use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Map, Number, Value};

/// JSON-RPC version string required on every MCP request and response.
pub const JSONRPC_VERSION: &str = "2.0";

/// Default MCP protocol version advertised during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

pub(crate) const COMPATIBLE_PROTOCOL_VERSIONS: &[&str] = &["2025-03-26", "2024-11-05"];

pub(crate) const ERR_PARSE: i64 = -32_700;
pub(crate) const ERR_INVALID_REQUEST: i64 = -32_600;
pub(crate) const ERR_METHOD_NOT_FOUND: i64 = -32_601;
pub(crate) const ERR_INVALID_PARAMS: i64 = -32_602;
pub(crate) const ERR_POLICY_FORBIDDEN: i64 = -32_003;

/// Structured JSON-RPC 2.0 error returned on malformed input, write attempts, or policy denials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpRpcError {
    pub code: i64,
    pub message: String,
    pub reason: String,
    pub category: &'static str,
}

impl McpRpcError {
    pub(crate) fn parse_error(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self {
            code: ERR_PARSE,
            message: reason.clone(),
            reason,
            category: "parse_error",
        }
    }

    pub(crate) fn invalid_request(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self {
            code: ERR_INVALID_REQUEST,
            message: reason.clone(),
            reason,
            category: "invalid_request",
        }
    }

    pub(crate) fn method_not_found(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self {
            code: ERR_METHOD_NOT_FOUND,
            message: reason.clone(),
            reason,
            category: "method_not_found",
        }
    }

    pub(crate) fn invalid_params(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self {
            code: ERR_INVALID_PARAMS,
            message: reason.clone(),
            reason,
            category: "invalid_params",
        }
    }

    pub(crate) fn write_forbidden(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self {
            code: ERR_POLICY_FORBIDDEN,
            message: reason.clone(),
            reason,
            category: "write_forbidden",
        }
    }

    pub(crate) fn policy_rejected(reason: impl Into<String>) -> Self {
        let reason = reason.into();
        Self {
            code: ERR_POLICY_FORBIDDEN,
            message: reason.clone(),
            reason,
            category: "policy_rejected",
        }
    }
}

impl fmt::Display for McpRpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MCP RPC error {}: {}", self.code, self.reason)
    }
}

impl std::error::Error for McpRpcError {}

/// Validated inbound JSON-RPC 2.0 request or notification.
#[derive(Debug, Clone)]
pub(crate) struct JsonRpcRequest {
    pub(crate) id: Option<Value>,
    pub(crate) method: String,
    pub(crate) params: Option<Value>,
}

struct StrictJsonSeed<'a> {
    duplicate_found: &'a mut bool,
}

impl<'de> DeserializeSeed<'de> for StrictJsonSeed<'_> {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(StrictJsonVisitor {
            duplicate_found: self.duplicate_found,
        })
    }
}

struct StrictJsonVisitor<'a> {
    duplicate_found: &'a mut bool,
}

impl<'de> Visitor<'de> for StrictJsonVisitor<'_> {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("strict JSON value without duplicate object keys or floating numbers")
    }

    fn visit_bool<E>(self, value: bool) -> Result<Self::Value, E> {
        Ok(Value::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E> {
        Ok(Value::Number(Number::from(value)))
    }

    fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E> {
        Ok(Value::Number(Number::from(value)))
    }

    fn visit_str<E>(self, value: &str) -> Result<Self::Value, E> {
        Ok(Value::String(value.to_owned()))
    }

    fn visit_string<E>(self, value: String) -> Result<Self::Value, E> {
        Ok(Value::String(value))
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut items = Vec::new();
        while let Some(elem) = seq.next_element_seed(StrictJsonSeed {
            duplicate_found: self.duplicate_found,
        })? {
            items.push(elem);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut obj = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if obj.contains_key(&key) {
                *self.duplicate_found = true;
                return Err(serde::de::Error::custom("mcp_duplicate_json_key"));
            }
            let value = map.next_value_seed(StrictJsonSeed {
                duplicate_found: self.duplicate_found,
            })?;
            obj.insert(key, value);
        }
        Ok(Value::Object(obj))
    }
}

/// Parses a single JSON line while rejecting duplicate object keys at every nesting depth.
pub(crate) fn parse_json_strict(raw: &str) -> Result<Value, McpRpcError> {
    let mut duplicate_found = false;
    let mut de = serde_json::Deserializer::from_str(raw);
    let seed = StrictJsonSeed {
        duplicate_found: &mut duplicate_found,
    };
    match seed.deserialize(&mut de) {
        Ok(value) => {
            de.end()
                .map_err(|_| McpRpcError::parse_error("mcp_trailing_json_tokens"))?;
            Ok(value)
        }
        Err(_) if duplicate_found => Err(McpRpcError::parse_error("mcp_duplicate_json_key")),
        Err(_) => Err(McpRpcError::parse_error("mcp_invalid_json")),
    }
}

/// Parses and validates a JSON-RPC 2.0 envelope from a raw JSON line.
pub(crate) fn parse_jsonrpc_request(line: &str) -> Result<JsonRpcRequest, (Value, McpRpcError)> {
    let value = parse_json_strict(line).map_err(|err| (Value::Null, err))?;
    let Some(obj) = value.as_object() else {
        return Err((
            Value::Null,
            McpRpcError::invalid_request("mcp_request_must_be_object"),
        ));
    };
    let id_for_err = extract_safe_id(obj.get("id"));
    if obj.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION) {
        return Err((
            id_for_err,
            McpRpcError::invalid_request("mcp_invalid_jsonrpc_version"),
        ));
    }
    let id = match obj.get("id") {
        None => None,
        Some(v) if is_valid_rpc_id(v) => Some(v.clone()),
        Some(_) => {
            return Err((
                Value::Null,
                McpRpcError::invalid_request("mcp_invalid_request_id"),
            ));
        }
    };
    let Some(method) = obj
        .get("method")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty())
    else {
        return Err((
            id_for_err,
            McpRpcError::invalid_request("mcp_missing_method"),
        ));
    };
    let params = obj.get("params").cloned();
    Ok(JsonRpcRequest {
        id,
        method: method.to_owned(),
        params,
    })
}

fn is_valid_rpc_id(value: &Value) -> bool {
    matches!(value, Value::String(_) | Value::Number(_) | Value::Null)
}

fn extract_safe_id(value: Option<&Value>) -> Value {
    match value {
        Some(v) if is_valid_rpc_id(v) => v.clone(),
        Some(_) | None => Value::Null,
    }
}

pub(crate) fn ok_response_line(id: Value, result: Value) -> String {
    let envelope = json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "result": result,
    });
    envelope.to_string()
}

pub(crate) fn err_response_line(id: Value, err: &McpRpcError) -> String {
    let envelope = json!({
        "jsonrpc": JSONRPC_VERSION,
        "id": id,
        "error": {
            "code": err.code,
            "message": err.message,
            "data": {
                "reason": err.reason,
                "category": err.category,
                "read_only": true,
            }
        }
    });
    envelope.to_string()
}

pub(crate) fn tool_ok_result(payload: Value) -> Value {
    let text = payload.to_string();
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": payload,
        "isError": false,
    })
}

pub(crate) fn tool_error_result(payload: Value) -> Value {
    let text = payload.to_string();
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": payload,
        "isError": true,
    })
}

pub(crate) fn format_utc_instant(instant: UtcInstant) -> String {
    let dt = instant.utc();
    let year = dt.year();
    let month = u8::from(dt.month());
    let day = dt.day();
    let hour = dt.hour();
    let minute = dt.minute();
    let second = dt.second();
    let millis = dt.millisecond();
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

pub(crate) fn utc_to_kst_yyyymmdd(instant: UtcInstant) -> Option<String> {
    let (kst_date, _) = instant.kst()?;
    let date = kst_date.date();
    let year = date.year();
    let month = u8::from(date.month());
    let day = date.day();
    Some(format!("{year:04}{month:02}{day:02}"))
}
