//! Strict response classification for GRVT `/full/v1/create_order`, `/full/v2/bulk_orders`,
//! and `/full/v1/cancel_order`.
use qb_types::time::UtcInstant;
use serde_json::Value;

use crate::adapters::grvt::{
    errors::{GrvtErrorKind, GrvtOrderStatus, GrvtRejectReason},
    http::GrvtHttpError,
    order::{GrvtAttachedOrderReceipt, GrvtCancelOutcome, GrvtOrderDispatchOutcome},
    order_wire::PreparedGrvtOrderWire,
    read_orders_parse::{is_empty_grvt_order_id, parse_order_row},
};

pub(crate) fn classify_create_order_reply(
    reply: &Value,
    prepared: &PreparedGrvtOrderWire,
    expected_native: &str,
    observed_at: UtcInstant,
) -> GrvtOrderDispatchOutcome {
    if prepared.is_bulk {
        return classify_bulk_reply(reply, prepared, expected_native, observed_at);
    }
    let Some(row) = reply.get("result") else {
        return GrvtOrderDispatchOutcome::Unknown {
            reason: "grvt_create_missing_result".to_owned(),
        };
    };
    classify_order_row(
        row,
        &prepared.parent_client_order_id,
        expected_native,
        Vec::new(),
        observed_at,
    )
}

fn classify_bulk_reply(
    reply: &Value,
    prepared: &PreparedGrvtOrderWire,
    expected_native: &str,
    observed_at: UtcInstant,
) -> GrvtOrderDispatchOutcome {
    let orders_opt = reply
        .get("result")
        .and_then(Value::as_object)
        .and_then(|r| r.get("orders"))
        .or_else(|| reply.get("orders"))
        .and_then(Value::as_array);
    let Some(rows) = orders_opt else {
        return GrvtOrderDispatchOutcome::Unknown {
            reason: "grvt_bulk_missing_orders".to_owned(),
        };
    };
    if rows.len() != prepared.attached_legs.len() + 1 {
        return GrvtOrderDispatchOutcome::Unknown {
            reason: "grvt_bulk_order_count_mismatch".to_owned(),
        };
    }
    let Some((first, attached_rows)) = rows.split_first() else {
        return GrvtOrderDispatchOutcome::Unknown {
            reason: "grvt_bulk_missing_parent".to_owned(),
        };
    };
    let parent_outcome = classify_order_row(
        first,
        &prepared.parent_client_order_id,
        expected_native,
        Vec::new(),
        observed_at,
    );
    match parent_outcome {
        GrvtOrderDispatchOutcome::Accepted {
            order_id,
            client_order_id,
            status,
            ..
        } => match parse_all_attached_legs(prepared, attached_rows.iter()) {
            Ok(attached) => GrvtOrderDispatchOutcome::Accepted {
                order_id,
                client_order_id,
                status,
                attached,
            },
            Err(reason) => GrvtOrderDispatchOutcome::Unknown { reason },
        },
        GrvtOrderDispatchOutcome::Pending {
            order_id,
            client_order_id,
            ..
        } => match parse_all_attached_legs(prepared, attached_rows.iter()) {
            Ok(attached) => GrvtOrderDispatchOutcome::Pending {
                order_id,
                client_order_id,
                attached,
            },
            Err(reason) => GrvtOrderDispatchOutcome::Unknown { reason },
        },
        rejected @ GrvtOrderDispatchOutcome::Rejected { .. } => {
            if let Err(reason) = verify_attached_legs_terminal_inactive(prepared, attached_rows) {
                return GrvtOrderDispatchOutcome::Unknown { reason };
            }
            rejected
        }
        unknown @ GrvtOrderDispatchOutcome::Unknown { .. } => unknown,
    }
}

fn parse_all_attached_legs<'a>(
    prepared: &PreparedGrvtOrderWire,
    attached_rows: impl Iterator<Item = &'a Value>,
) -> Result<Vec<GrvtAttachedOrderReceipt>, String> {
    let mut attached = Vec::with_capacity(prepared.attached_legs.len());
    for ((trigger_type, expected_cid), row) in prepared.attached_legs.iter().zip(attached_rows) {
        attached.push(parse_attached_leg_receipt(row, trigger_type, expected_cid)?);
    }
    Ok(attached)
}

fn verify_attached_legs_terminal_inactive(
    prepared: &PreparedGrvtOrderWire,
    attached_rows: &[Value],
) -> Result<(), String> {
    if attached_rows.len() != prepared.attached_legs.len() {
        return Err("grvt_bulk_parent_rejected_attached_unverified:count_mismatch".to_owned());
    }
    for ((_, expected_cid), row) in prepared.attached_legs.iter().zip(attached_rows) {
        let obj = row.as_object().ok_or_else(|| {
            "grvt_bulk_parent_rejected_attached_unverified:row_not_object".to_owned()
        })?;
        let actual_cid = obj
            .get("metadata")
            .and_then(Value::as_object)
            .and_then(|m| m.get("client_order_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "grvt_bulk_parent_rejected_attached_unverified:missing_client_order_id".to_owned()
            })?;
        if actual_cid != expected_cid {
            return Err(
                "grvt_bulk_parent_rejected_attached_unverified:client_order_id_mismatch".to_owned(),
            );
        }
        let state = obj.get("state").and_then(Value::as_object).ok_or_else(|| {
            "grvt_bulk_parent_rejected_attached_unverified:missing_state".to_owned()
        })?;
        let status =
            GrvtOrderStatus::parse_allowlisted(state.get("status").and_then(Value::as_str))
                .ok_or_else(|| {
                    "grvt_bulk_parent_rejected_attached_unverified:missing_status".to_owned()
                })?;
        match status {
            GrvtOrderStatus::Rejected | GrvtOrderStatus::Cancelled => {}
            GrvtOrderStatus::Pending | GrvtOrderStatus::Open | GrvtOrderStatus::Filled => {
                return Err("grvt_bulk_parent_rejected_attached_active".to_owned());
            }
            GrvtOrderStatus::Unrecognized => {
                return Err(
                    "grvt_bulk_parent_rejected_attached_unverified:unrecognized_status".to_owned(),
                );
            }
        }
    }
    Ok(())
}

fn parse_attached_leg_receipt(
    row: &Value,
    trigger_type: &str,
    expected_cid: &str,
) -> Result<GrvtAttachedOrderReceipt, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "grvt_bulk_attached_row_not_object".to_owned())?;
    let actual_cid = obj
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("client_order_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "grvt_bulk_attached_missing_client_order_id".to_owned())?;
    if actual_cid != expected_cid {
        return Err("grvt_bulk_attached_client_order_id_mismatch".to_owned());
    }
    let state = obj
        .get("state")
        .and_then(Value::as_object)
        .ok_or_else(|| "grvt_bulk_attached_missing_state".to_owned())?;
    let status = GrvtOrderStatus::parse_allowlisted(state.get("status").and_then(Value::as_str))
        .ok_or_else(|| "grvt_bulk_attached_missing_status".to_owned())?;
    match status {
        GrvtOrderStatus::Pending | GrvtOrderStatus::Open => {}
        GrvtOrderStatus::Rejected => {
            let reason = GrvtRejectReason::parse_allowlisted(
                state.get("reject_reason").and_then(Value::as_str),
            )
            .map_or("UNSPECIFIED", GrvtRejectReason::as_str);
            return Err(format!("grvt_bulk_attached_rejected:{reason}"));
        }
        GrvtOrderStatus::Filled | GrvtOrderStatus::Cancelled | GrvtOrderStatus::Unrecognized => {
            return Err(format!(
                "grvt_bulk_attached_unexpected_status:{}",
                status.as_str()
            ));
        }
    }
    let raw_oid = obj.get("order_id").and_then(Value::as_str);
    let order_id = (!is_empty_grvt_order_id(raw_oid))
        .then(|| raw_oid.map(str::to_owned))
        .flatten();
    Ok(GrvtAttachedOrderReceipt {
        trigger_type: trigger_type.to_owned(),
        client_order_id: expected_cid.to_owned(),
        order_id,
    })
}

fn classify_order_row(
    row: &Value,
    expected_cid: &str,
    expected_native: &str,
    attached: Vec<GrvtAttachedOrderReceipt>,
    observed_at: UtcInstant,
) -> GrvtOrderDispatchOutcome {
    let Some(obj) = row.as_object() else {
        return GrvtOrderDispatchOutcome::Unknown {
            reason: "grvt_create_row_not_object".to_owned(),
        };
    };
    let state = obj.get("state").and_then(Value::as_object);
    if state.and_then(|s| s.get("status")).and_then(Value::as_str) == Some("REJECTED") {
        let reason = GrvtRejectReason::parse_allowlisted(
            state
                .and_then(|s| s.get("reject_reason"))
                .and_then(Value::as_str),
        )
        .unwrap_or(GrvtRejectReason::Unrecognized);
        if reason.is_inconclusive_unknown() {
            return GrvtOrderDispatchOutcome::Unknown {
                reason: format!("grvt_rejected_inconclusive:{}", reason.as_str()),
            };
        }
        let kind = if reason.is_funds_related() {
            GrvtErrorKind::InsufficientFunds
        } else {
            GrvtErrorKind::InvalidOrder
        };
        return GrvtOrderDispatchOutcome::Rejected {
            kind,
            code: None,
            reject_reason: Some(reason),
        };
    }
    let snap = match parse_order_row(row, Some(expected_native), observed_at) {
        Ok(s) => s,
        Err(reason) => return GrvtOrderDispatchOutcome::Unknown { reason },
    };
    if let Some(cid) = &snap.client_order_id {
        if cid != expected_cid {
            return GrvtOrderDispatchOutcome::Unknown {
                reason: "grvt_create_client_order_id_mismatch".to_owned(),
            };
        }
    }
    match (snap.status, snap.order_id) {
        (GrvtOrderStatus::Open | GrvtOrderStatus::Filled, Some(oid)) => {
            GrvtOrderDispatchOutcome::Accepted {
                order_id: oid,
                client_order_id: expected_cid.to_owned(),
                status: snap.status,
                attached,
            }
        }
        (GrvtOrderStatus::Pending, oid) => GrvtOrderDispatchOutcome::Pending {
            order_id: oid,
            client_order_id: expected_cid.to_owned(),
            attached,
        },
        (GrvtOrderStatus::Open | GrvtOrderStatus::Filled, None) => {
            GrvtOrderDispatchOutcome::Pending {
                order_id: None,
                client_order_id: expected_cid.to_owned(),
                attached,
            }
        }
        (
            GrvtOrderStatus::Cancelled | GrvtOrderStatus::Rejected | GrvtOrderStatus::Unrecognized,
            _,
        ) => GrvtOrderDispatchOutcome::Unknown {
            reason: format!("grvt_create_unexpected_status:{}", snap.status.as_str()),
        },
    }
}

pub(crate) fn classify_order_http_error(err: GrvtHttpError) -> GrvtOrderDispatchOutcome {
    match err {
        GrvtHttpError::Api(api) if api.is_definite_reject() => GrvtOrderDispatchOutcome::Rejected {
            kind: api.kind,
            code: api.code,
            reject_reason: None,
        },
        other @ (GrvtHttpError::ForbiddenPath
        | GrvtHttpError::ForbiddenHost
        | GrvtHttpError::InvalidTarget
        | GrvtHttpError::SessionMissing
        | GrvtHttpError::Transport(_)
        | GrvtHttpError::InvalidJson(_)
        | GrvtHttpError::Api(_)) => GrvtOrderDispatchOutcome::Unknown {
            reason: other.to_string(),
        },
    }
}

pub(crate) fn classify_cancel_http_error(err: GrvtHttpError) -> GrvtCancelOutcome {
    match err {
        GrvtHttpError::Api(api) if api.is_definite_reject() => GrvtCancelOutcome::Rejected {
            kind: api.kind,
            code: api.code,
        },
        other @ (GrvtHttpError::ForbiddenPath
        | GrvtHttpError::ForbiddenHost
        | GrvtHttpError::InvalidTarget
        | GrvtHttpError::SessionMissing
        | GrvtHttpError::Transport(_)
        | GrvtHttpError::InvalidJson(_)
        | GrvtHttpError::Api(_)) => GrvtCancelOutcome::Unknown {
            reason: other.to_string(),
        },
    }
}
