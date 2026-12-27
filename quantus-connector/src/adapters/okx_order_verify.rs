//! post-serialization OKX `tag` / `broker-id` verifier and OKX V5 order/cancel response parsers.
use std::collections::BTreeSet;

use qb_http_client::StatusCode;
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::{
        okx_auth::{is_valid_broker_code, is_valid_cl_ord_id, is_valid_inst_id},
        okx_order::{OkxCancelOutcome, OkxOrderDispatchOutcome, OkxOrderError, OkxOrderRowOutcome},
        okx_order_json::parse_json_reject_duplicate_keys,
        okx_order_wire::{OKX_BATCH_ORDERS_PATH, OKX_MAX_BATCH_SIZE, OKX_SINGLE_ORDER_PATH},
        okx_parse::{classify_okx_non_ok_status, sanitize_okx_code},
    },
    core::parse_strict_decimal,
};

/// Strict post-serialization verification enforced immediately before `NoRetry::send`.
pub(crate) fn verify_serialized_order_envelope(
    path: &str,
    is_batch: bool,
    broker_id_header: Option<&str>,
    body: &[u8],
    expected_broker_code: &str,
) -> Result<usize, OkxOrderError> {
    if !is_valid_broker_code(expected_broker_code) {
        return Err(OkxOrderError::pre_send_rejected("invalid_okx_broker_code"));
    }
    let expected_path = if is_batch {
        OKX_BATCH_ORDERS_PATH
    } else {
        OKX_SINGLE_ORDER_PATH
    };
    if path != expected_path {
        return Err(OkxOrderError::pre_send_rejected(
            "okx_unexpected_order_path",
        ));
    }
    if broker_id_header != Some(expected_broker_code) {
        return Err(OkxOrderError::pre_send_rejected(
            "okx_broker_id_header_missing_or_mismatch",
        ));
    }
    let payload = parse_json_reject_duplicate_keys(body)?;
    if is_batch {
        let Some(rows) = payload.as_array() else {
            return Err(OkxOrderError::pre_send_rejected("okx_batch_body_not_array"));
        };
        if rows.is_empty() || rows.len() > OKX_MAX_BATCH_SIZE {
            return Err(OkxOrderError::pre_send_rejected(
                "okx_batch_body_invalid_length",
            ));
        }
        let mut seen_cl_ord_ids = BTreeSet::new();
        for (idx, row) in rows.iter().enumerate() {
            verify_order_row(row, expected_broker_code, Some(idx))?;
            if let Some(cl_id) = row
                .as_object()
                .and_then(|obj| obj.get("clOrdId"))
                .and_then(Value::as_str)
            {
                if !seen_cl_ord_ids.insert(cl_id.to_owned()) {
                    return Err(OkxOrderError::pre_send_rejected(
                        "okx_batch_duplicate_cl_ord_id",
                    ));
                }
            }
        }
        Ok(rows.len())
    } else {
        verify_order_row(&payload, expected_broker_code, None)?;
        Ok(1)
    }
}

fn verify_order_row(
    row: &Value,
    expected_broker_code: &str,
    batch_index: Option<usize>,
) -> Result<(), OkxOrderError> {
    let Some(obj) = row.as_object() else {
        return Err(OkxOrderError::pre_send_rejected("okx_order_row_not_object"));
    };
    verify_row_tag(obj, expected_broker_code, batch_index)?;
    verify_row_required_fields(obj)?;
    verify_row_cl_ord_id_and_algo(obj)
}

fn verify_row_tag(
    obj: &Map<String, Value>,
    expected_broker_code: &str,
    batch_index: Option<usize>,
) -> Result<(), OkxOrderError> {
    match obj.get("tag").and_then(Value::as_str) {
        None => {
            let reason = match batch_index {
                Some(idx) => format!("okx_batch_row_{idx}_missing_body_tag"),
                None => "okx_missing_body_tag".to_owned(),
            };
            Err(OkxOrderError::pre_send_rejected(reason))
        }
        Some(actual) if actual != expected_broker_code => {
            let reason = match batch_index {
                Some(idx) => format!("okx_batch_row_{idx}_body_tag_mismatch"),
                None => "okx_body_tag_mismatch".to_owned(),
            };
            Err(OkxOrderError::pre_send_rejected(reason))
        }
        Some(_) => Ok(()),
    }
}

fn verify_row_required_fields(obj: &Map<String, Value>) -> Result<(), OkxOrderError> {
    let inst_id = obj
        .get("instId")
        .and_then(Value::as_str)
        .filter(|val| is_valid_inst_id(val));
    if inst_id.is_none() {
        return Err(OkxOrderError::pre_send_rejected(
            "okx_missing_or_invalid_inst_id",
        ));
    }
    let side = obj
        .get("side")
        .and_then(Value::as_str)
        .filter(|val| matches!(*val, "buy" | "sell"));
    if side.is_none() {
        return Err(OkxOrderError::pre_send_rejected(
            "okx_missing_or_invalid_side",
        ));
    }
    let ord_type = obj
        .get("ordType")
        .and_then(Value::as_str)
        .filter(|val| matches!(*val, "limit" | "market" | "ioc"));
    if ord_type.is_none() {
        return Err(OkxOrderError::pre_send_rejected(
            "okx_missing_or_invalid_ord_type",
        ));
    }
    let td_mode = obj
        .get("tdMode")
        .and_then(Value::as_str)
        .filter(|val| matches!(*val, "cash" | "cross" | "isolated"));
    if td_mode.is_none() {
        return Err(OkxOrderError::pre_send_rejected(
            "okx_missing_or_invalid_td_mode",
        ));
    }
    let sz_ok = obj
        .get("sz")
        .and_then(Value::as_str)
        .and_then(parse_strict_decimal)
        .is_some_and(|val| val > Decimal::ZERO);
    if !sz_ok {
        return Err(OkxOrderError::pre_send_rejected(
            "okx_invalid_or_non_positive_sz",
        ));
    }
    if let Some(px_val) = obj.get("px") {
        let px_ok = px_val
            .as_str()
            .and_then(parse_strict_decimal)
            .is_some_and(|val| val > Decimal::ZERO);
        if !px_ok {
            return Err(OkxOrderError::pre_send_rejected(
                "okx_invalid_or_non_positive_px",
            ));
        }
    }
    Ok(())
}

fn verify_row_cl_ord_id_and_algo(obj: &Map<String, Value>) -> Result<(), OkxOrderError> {
    if let Some(cl_val) = obj.get("clOrdId") {
        let Some(cl_str) = cl_val.as_str() else {
            return Err(OkxOrderError::pre_send_rejected("invalid_okx_cl_ord_id"));
        };
        if !is_valid_cl_ord_id(cl_str) {
            return Err(OkxOrderError::pre_send_rejected("invalid_okx_cl_ord_id"));
        }
    }
    if let Some(algos) = obj.get("attachAlgoOrds") {
        let Some(items) = algos.as_array() else {
            return Err(OkxOrderError::pre_send_rejected(
                "okx_attach_algo_not_array",
            ));
        };
        for item in items {
            let Some(algo_obj) = item.as_object() else {
                return Err(OkxOrderError::pre_send_rejected(
                    "okx_attach_algo_row_not_object",
                ));
            };
            if algo_obj.contains_key("tag") {
                return Err(OkxOrderError::pre_send_rejected(
                    "okx_attach_algo_must_not_contain_tag",
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn parse_order_response(
    status: StatusCode,
    raw_body: &[u8],
    is_batch: bool,
    expected_rows: usize,
) -> OkxOrderDispatchOutcome {
    if status != StatusCode::OK {
        return OkxOrderDispatchOutcome::Unknown {
            reason: classify_okx_non_ok_status(status, raw_body),
        };
    }
    let Ok(payload) = serde_json::from_slice::<Value>(raw_body) else {
        return OkxOrderDispatchOutcome::Unknown {
            reason: "invalid_okx_order_json".to_owned(),
        };
    };
    let Some(obj) = payload.as_object() else {
        return OkxOrderDispatchOutcome::Unknown {
            reason: "okx_order_non_object_response".to_owned(),
        };
    };
    let top_code = obj.get("code").and_then(Value::as_str);
    let top_msg = obj.get("msg").and_then(Value::as_str).unwrap_or_default();
    let rows = obj.get("data").and_then(Value::as_array);
    if is_batch {
        let Some(items) = rows else {
            return unknown_or_top_error(top_code, top_msg);
        };
        if items.len() != expected_rows {
            return OkxOrderDispatchOutcome::Unknown {
                reason: "okx_batch_response_length_mismatch".to_owned(),
            };
        }
        let parsed = items.iter().map(parse_order_row).collect();
        OkxOrderDispatchOutcome::Batch(parsed)
    } else {
        match rows.and_then(|items| items.first()) {
            Some(first) => OkxOrderDispatchOutcome::Single(parse_order_row(first)),
            None => unknown_or_top_error(top_code, top_msg),
        }
    }
}

fn unknown_or_top_error(top_code: Option<&str>, top_msg: &str) -> OkxOrderDispatchOutcome {
    match top_code {
        Some(code) if code != "0" => {
            OkxOrderDispatchOutcome::Single(OkxOrderRowOutcome::Rejected {
                s_code: sanitize_okx_code(code),
                s_msg: top_msg.to_owned(),
            })
        }
        _ => OkxOrderDispatchOutcome::Unknown {
            reason: "okx_order_missing_data".to_owned(),
        },
    }
}

fn parse_order_row(row: &Value) -> OkxOrderRowOutcome {
    let Some(obj) = row.as_object() else {
        return OkxOrderRowOutcome::Unknown {
            reason: "okx_order_row_not_object".to_owned(),
        };
    };
    let Some(s_code) = obj.get("sCode").and_then(Value::as_str) else {
        return OkxOrderRowOutcome::Unknown {
            reason: "okx_order_missing_s_code".to_owned(),
        };
    };
    if s_code != "0" {
        let s_msg = obj
            .get("sMsg")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        return OkxOrderRowOutcome::Rejected {
            s_code: sanitize_okx_code(s_code),
            s_msg,
        };
    }
    let Some(ord_id) = obj
        .get("ordId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return OkxOrderRowOutcome::Unknown {
            reason: "okx_order_missing_ord_id".to_owned(),
        };
    };
    let cl_ord_id = obj
        .get("clOrdId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    OkxOrderRowOutcome::Accepted {
        ord_id: ord_id.to_owned(),
        cl_ord_id,
    }
}

pub(crate) fn parse_cancel_response(status: StatusCode, raw_body: &[u8]) -> OkxCancelOutcome {
    if status != StatusCode::OK {
        return OkxCancelOutcome::Unknown {
            reason: classify_okx_non_ok_status(status, raw_body),
        };
    }
    let Ok(payload) = serde_json::from_slice::<Value>(raw_body) else {
        return OkxCancelOutcome::Unknown {
            reason: "invalid_okx_cancel_json".to_owned(),
        };
    };
    let Some(first) = payload
        .as_object()
        .and_then(|obj| obj.get("data"))
        .and_then(Value::as_array)
        .and_then(|rows| rows.first())
        .and_then(Value::as_object)
    else {
        return OkxCancelOutcome::Unknown {
            reason: "okx_cancel_missing_data".to_owned(),
        };
    };
    let Some(s_code) = first.get("sCode").and_then(Value::as_str) else {
        return OkxCancelOutcome::Unknown {
            reason: "okx_cancel_missing_s_code".to_owned(),
        };
    };
    if s_code != "0" {
        let s_msg = first
            .get("sMsg")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        return OkxCancelOutcome::Rejected {
            s_code: sanitize_okx_code(s_code),
            s_msg,
        };
    }
    let ord_id = first
        .get("ordId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let cl_ord_id = first
        .get("clOrdId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    OkxCancelOutcome::CancelAck { ord_id, cl_ord_id }
}

#[cfg(test)]
#[path = "okx_order_verify_tests.rs"]
mod tests;
