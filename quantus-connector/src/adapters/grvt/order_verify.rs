//! Post-serialization envelope verification for GRVT order payloads.
use serde_json::Value;

use crate::adapters::grvt::{
    http_json::parse_grvt_json_strict, order::GrvtOrderError, signing::GRVT_BUILDER_FEE_STR,
};

pub(crate) fn verify_serialized_order_envelope(
    body: &[u8],
    is_bulk: bool,
    expected_sub: &str,
    expected_cids: &[String],
    expected_builder: Option<&str>,
) -> Result<(), GrvtOrderError> {
    let parsed = parse_grvt_json_strict(body)
        .map_err(|_| GrvtOrderError::pre_send_rejected("grvt_serialized_envelope_invalid_json"))?;
    if contains_forbidden_key(&parsed, "market_reference_price") {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_wire_leaked_market_reference_price",
        ));
    }
    let root = parsed
        .as_object()
        .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_envelope_not_object"))?;
    let orders: Vec<&Value> = if is_bulk {
        if root.get("sub_account_id").and_then(Value::as_str) != Some(expected_sub) {
            return Err(GrvtOrderError::pre_send_rejected(
                "grvt_bulk_sub_account_mismatch",
            ));
        }
        root.get("orders")
            .and_then(Value::as_array)
            .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_bulk_missing_orders"))?
            .iter()
            .collect()
    } else {
        vec![root
            .get("order")
            .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_single_missing_order"))?]
    };
    if orders.len() != expected_cids.len() {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_envelope_order_count_mismatch",
        ));
    }
    for (idx, (order_val, expected_cid)) in orders.iter().zip(expected_cids.iter()).enumerate() {
        verify_single_order_obj(
            order_val,
            expected_sub,
            expected_cid,
            expected_builder,
            idx > 0,
        )?;
    }
    Ok(())
}

fn verify_single_order_obj(
    order_val: &Value,
    expected_sub: &str,
    expected_cid: &str,
    expected_builder: Option<&str>,
    is_trigger_leg: bool,
) -> Result<(), GrvtOrderError> {
    let obj = order_val
        .as_object()
        .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_order_entry_not_object"))?;
    if obj.get("sub_account_id").and_then(Value::as_str) != Some(expected_sub) {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_order_sub_account_mismatch",
        ));
    }
    let cid = obj
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("client_order_id"))
        .and_then(Value::as_str);
    if cid != Some(expected_cid) {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_order_client_order_id_mismatch",
        ));
    }
    verify_builder_fields(obj, expected_builder)?;
    if is_trigger_leg {
        verify_trigger_leg_fields(obj)?;
    }
    Ok(())
}

fn verify_builder_fields(
    obj: &serde_json::Map<String, Value>,
    expected_builder: Option<&str>,
) -> Result<(), GrvtOrderError> {
    match expected_builder {
        Some(builder) => {
            if obj.get("builder").and_then(Value::as_str) != Some(builder)
                || obj.get("builder_fee").and_then(Value::as_str) != Some(GRVT_BUILDER_FEE_STR)
            {
                return Err(GrvtOrderError::pre_send_rejected(
                    "grvt_order_builder_fee_mismatch",
                ));
            }
        }
        None => {
            if let Some(fee) = obj.get("builder_fee") {
                if fee.as_str() != Some(GRVT_BUILDER_FEE_STR) {
                    return Err(GrvtOrderError::pre_send_rejected(
                        "grvt_order_builder_fee_non_zero",
                    ));
                }
            }
        }
    }
    Ok(())
}

fn verify_trigger_leg_fields(obj: &serde_json::Map<String, Value>) -> Result<(), GrvtOrderError> {
    let tpsl = obj
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("trigger"))
        .and_then(Value::as_object)
        .and_then(|t| t.get("tpsl"))
        .and_then(Value::as_object)
        .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_trigger_missing_tpsl"))?;
    if obj.get("reduce_only").and_then(Value::as_bool) != Some(true)
        || tpsl.get("close_position").and_then(Value::as_bool) != Some(false)
        || tpsl.get("is_split_position").and_then(Value::as_bool) != Some(false)
    {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_trigger_tpsl_invariant_violation",
        ));
    }
    Ok(())
}

fn contains_forbidden_key(val: &Value, target: &str) -> bool {
    match val {
        Value::Object(map) => {
            map.contains_key(target) || map.values().any(|v| contains_forbidden_key(v, target))
        }
        Value::Array(items) => items.iter().any(|v| contains_forbidden_key(v, target)),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => false,
    }
}
