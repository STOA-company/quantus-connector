//! Strict fail-closed Hyperliquid `/exchange` order and cancel reply classification helpers.
//!
//! Only documented, well-formed Hyperliquid rejections close an attempt as `Rejected`. Every
//! malformed, multi-item, mismatched-CLOID, non-positive, overfilled, or unexpected response is
//! surfaced as `PendingReconcile` and persisted as `AttemptOutcome::Unknown`.
use qb_types::{time::UtcInstant, Qty};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    adapters::hyperliquid::{
        env::hl_normalize_cloid,
        order::HlExchangeOrderStatus,
        order_wire::{HlOrderTypeSpec, HlTimeInForce},
    },
    core::parse_strict_decimal,
    order::AttemptOutcome,
};

pub(crate) enum CancelReplyClass {
    Accepted,
    Rejected(String),
    PendingReconcile(String),
}

pub(crate) fn classify_order_reply(
    raw: &Value,
    order_type: HlOrderTypeSpec,
    expected_cloid: &str,
    requested_qty_dec: Decimal,
    requested_qty: &Qty,
    observed_at: UtcInstant,
) -> (HlExchangeOrderStatus, AttemptOutcome) {
    let Some(top_status) = raw.get("status").and_then(Value::as_str) else {
        return pending("hl_order_reply_missing_status", observed_at);
    };
    if top_status == "err" {
        return match raw.get("response").and_then(Value::as_str) {
            Some(msg) if !msg.trim().is_empty() => rejected("hl_exchange_status_err", observed_at),
            _ => pending("hl_order_reply_malformed_err", observed_at),
        };
    }
    if top_status != "ok" {
        return pending("hl_order_reply_unexpected_status", observed_at);
    }
    if raw.pointer("/response/type").and_then(Value::as_str) != Some("order") {
        return pending("hl_order_reply_unexpected_response_type", observed_at);
    }
    let Some(statuses) = raw
        .pointer("/response/data/statuses")
        .and_then(Value::as_array)
    else {
        return pending("hl_order_reply_missing_statuses", observed_at);
    };
    if statuses.len() != 1 {
        return pending("hl_order_reply_unexpected_status_count", observed_at);
    }
    let Some(first_obj) = statuses.first().and_then(Value::as_object) else {
        return pending("hl_order_reply_status_not_object", observed_at);
    };
    if first_obj.len() != 1 {
        return pending("hl_order_reply_ambiguous_status_keys", observed_at);
    }
    if let Some(resting) = first_obj.get("resting") {
        if matches!(
            order_type,
            HlOrderTypeSpec::Limit {
                tif: HlTimeInForce::Ioc
            }
        ) {
            return pending("hl_order_reply_ioc_unexpected_resting", observed_at);
        }
        return parse_resting_status(resting, expected_cloid, requested_qty, observed_at);
    }
    if let Some(filled) = first_obj.get("filled") {
        if matches!(
            order_type,
            HlOrderTypeSpec::Limit {
                tif: HlTimeInForce::Alo
            }
        ) {
            return pending("hl_order_reply_alo_unexpected_filled", observed_at);
        }
        return parse_filled_status(
            filled,
            expected_cloid,
            requested_qty_dec,
            requested_qty,
            observed_at,
        );
    }
    if let Some(err_val) = first_obj.get("error") {
        return match err_val.as_str() {
            Some(msg) if !msg.trim().is_empty() => {
                rejected("hl_exchange_order_rejected", observed_at)
            }
            _ => pending("hl_order_reply_malformed_error_item", observed_at),
        };
    }
    pending("hl_order_reply_unrecognized_status", observed_at)
}

pub(crate) fn classify_cancel_reply(raw: &Value) -> CancelReplyClass {
    let Some(top_status) = raw.get("status").and_then(Value::as_str) else {
        return CancelReplyClass::PendingReconcile("hl_cancel_reply_missing_status".to_owned());
    };
    if top_status == "err" {
        return match raw.get("response").and_then(Value::as_str) {
            Some(msg) if !msg.trim().is_empty() => {
                CancelReplyClass::Rejected("hl_cancel_exchange_err".to_owned())
            }
            _ => CancelReplyClass::PendingReconcile("hl_cancel_reply_malformed_err".to_owned()),
        };
    }
    if top_status != "ok" {
        return CancelReplyClass::PendingReconcile("hl_cancel_reply_unexpected_status".to_owned());
    }
    let resp_type = raw.pointer("/response/type").and_then(Value::as_str);
    if !matches!(resp_type, Some("cancel" | "cancelByCloid")) {
        return CancelReplyClass::PendingReconcile(
            "hl_cancel_reply_unexpected_response_type".to_owned(),
        );
    }
    let Some(statuses) = raw
        .pointer("/response/data/statuses")
        .and_then(Value::as_array)
    else {
        return CancelReplyClass::PendingReconcile("hl_cancel_reply_missing_statuses".to_owned());
    };
    if statuses.len() != 1 {
        return CancelReplyClass::PendingReconcile(
            "hl_cancel_reply_unexpected_status_count".to_owned(),
        );
    }
    match statuses.first() {
        Some(Value::String(s)) if s == "success" => CancelReplyClass::Accepted,
        Some(Value::Object(map)) if map.len() == 1 => {
            match map.get("error").and_then(Value::as_str) {
                Some(msg) if !msg.trim().is_empty() => {
                    CancelReplyClass::Rejected("hl_cancel_status_error".to_owned())
                }
                _ => {
                    CancelReplyClass::PendingReconcile("hl_cancel_reply_malformed_error".to_owned())
                }
            }
        }
        _ => CancelReplyClass::PendingReconcile("hl_cancel_unexpected_response".to_owned()),
    }
}

fn parse_resting_status(
    resting: &Value,
    expected_cloid: &str,
    requested_qty: &Qty,
    observed_at: UtcInstant,
) -> (HlExchangeOrderStatus, AttemptOutcome) {
    let Some(oid) = resting
        .get("oid")
        .and_then(Value::as_u64)
        .filter(|&v| v > 0)
    else {
        return pending("hl_resting_missing_or_zero_oid", observed_at);
    };
    let cloid = match parse_and_verify_cloid(resting, expected_cloid) {
        Ok(c) => c,
        Err(reason) => return pending(reason, observed_at),
    };
    (
        HlExchangeOrderStatus::Resting { oid, cloid },
        AttemptOutcome::Accepted {
            vendor_id: oid.to_string(),
            accepted_qty: requested_qty.clone(),
            observed_at,
        },
    )
}

fn parse_filled_status(
    filled: &Value,
    expected_cloid: &str,
    requested_qty_dec: Decimal,
    requested_qty: &Qty,
    observed_at: UtcInstant,
) -> (HlExchangeOrderStatus, AttemptOutcome) {
    let Some(oid) = filled.get("oid").and_then(Value::as_u64).filter(|&v| v > 0) else {
        return pending("hl_filled_missing_or_zero_oid", observed_at);
    };
    let Some(total_sz) = filled
        .get("totalSz")
        .and_then(Value::as_str)
        .and_then(parse_strict_decimal)
        .filter(|&v| v > Decimal::ZERO && v <= requested_qty_dec)
    else {
        return pending("hl_filled_invalid_total_sz", observed_at);
    };
    let Some(avg_px) = filled
        .get("avgPx")
        .and_then(Value::as_str)
        .and_then(parse_strict_decimal)
        .filter(|&v| v > Decimal::ZERO)
    else {
        return pending("hl_filled_invalid_avg_px", observed_at);
    };
    let cloid = match parse_and_verify_cloid(filled, expected_cloid) {
        Ok(c) => c,
        Err(reason) => return pending(reason, observed_at),
    };
    let partial = total_sz < requested_qty_dec;
    (
        HlExchangeOrderStatus::Filled {
            oid,
            total_sz,
            avg_px,
            cloid,
            partial,
        },
        AttemptOutcome::Accepted {
            vendor_id: oid.to_string(),
            accepted_qty: requested_qty.clone(),
            observed_at,
        },
    )
}

fn parse_and_verify_cloid(
    obj: &Value,
    expected_cloid: &str,
) -> Result<Option<String>, &'static str> {
    match obj.get("cloid") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let norm = hl_normalize_cloid(raw).map_err(|_| "hl_reply_invalid_cloid")?;
            if norm != expected_cloid {
                return Err("hl_reply_cloid_mismatch");
            }
            Ok(Some(norm))
        }
        Some(_) => Err("hl_reply_cloid_not_string"),
    }
}

fn rejected(reason: &str, observed_at: UtcInstant) -> (HlExchangeOrderStatus, AttemptOutcome) {
    (
        HlExchangeOrderStatus::Rejected {
            reason: reason.to_owned(),
        },
        AttemptOutcome::Rejected {
            reason: reason.to_owned(),
            observed_at,
        },
    )
}

fn pending(reason: &str, observed_at: UtcInstant) -> (HlExchangeOrderStatus, AttemptOutcome) {
    (
        HlExchangeOrderStatus::PendingReconcile {
            reason: reason.to_owned(),
        },
        AttemptOutcome::Unknown {
            reason: reason.to_owned(),
            observed_at,
        },
    )
}
