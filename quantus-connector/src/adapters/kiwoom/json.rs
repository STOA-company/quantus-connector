//! Strict JSON parser that recursively rejects duplicate object keys at every nesting depth.
use std::fmt;

use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Number, Value};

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
        formatter.write_str("valid JSON value without duplicate object keys")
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
                return Err(serde::de::Error::custom("kiwoom_duplicate_json_key"));
            }
            let value = map.next_value_seed(StrictJsonSeed {
                duplicate_found: self.duplicate_found,
            })?;
            obj.insert(key, value);
        }
        Ok(Value::Object(obj))
    }
}

/// Parses raw JSON bytes into a top-level JSON object, rejecting duplicate keys at any depth.
pub(crate) fn parse_json_reject_duplicate_keys(body: &[u8]) -> Result<Map<String, Value>, String> {
    let mut duplicate_found = false;
    let mut de = serde_json::Deserializer::from_slice(body);
    let seed = StrictJsonSeed {
        duplicate_found: &mut duplicate_found,
    };
    let value = match seed.deserialize(&mut de) {
        Ok(val) => {
            de.end().map_err(|_| "kiwoom_invalid_json".to_owned())?;
            val
        }
        Err(_) if duplicate_found => return Err("kiwoom_duplicate_json_key".to_owned()),
        Err(_) => return Err("kiwoom_invalid_json".to_owned()),
    };
    match value {
        Value::Object(map) => Ok(map),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_) => {
            Err("kiwoom_non_object_json".to_owned())
        }
    }
}
