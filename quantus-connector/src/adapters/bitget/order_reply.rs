//! Strict response parsers and fail-closed failure classification for Bitget order/cancel writes.
use qb_http_client::{header::HeaderMap, StatusCode};
use serde_json::Value;

use crate::{
    adapters::bitget::{
        errors::{
            is_definite_write_rejection, unwrap_bitget_envelope, BitgetErrorKind,
            BitgetRateLimitInfo, BitgetWireError,
        },
        order::{BitgetCancelOutcome, BitgetNewOrderRequest, BitgetOrderDispatchOutcome},
        order_wire::{PreparedCancelWire, PreparedNewOrderWire},
        read_parse::first_data_object,
        types::{BitgetMarginMode, BitgetOrderUnit},
    },
    core::is_safe_identifier,
};

pub(crate) enum WriteFailureClass {
    DefiniteReject {
        code: String,
        msg: String,
        error_kind: BitgetErrorKind,
    },
    Unknown {
        reason: String,
        rate_limit: Option<BitgetRateLimitInfo>,
    },
}

pub(crate) fn classify_write_wire_error(err: BitgetWireError) -> WriteFailureClass {
    if is_definite_write_rejection(&err) {
        if let Some(code) = err.code {
            return WriteFailureClass::DefiniteReject {
                code,
                msg: err.msg,
                error_kind: err.kind,
            };
        }
    }
    WriteFailureClass::Unknown {
        reason: err.reason,
        rate_limit: err.rate_limit.map(|b| *b),
    }
}

pub(crate) fn parse_place_order_response(
    status: StatusCode,
    headers: &HeaderMap,
    raw_body: &[u8],
    prepared: &PreparedNewOrderWire,
) -> Result<BitgetOrderDispatchOutcome, BitgetWireError> {
    let env = unwrap_bitget_envelope(status, headers, raw_body)?;
    let Some(first) = first_data_object(&env.data) else {
        return Ok(BitgetOrderDispatchOutcome::Unknown {
            reason: "bitget_order_missing_data_object".to_owned(),
            rate_limit: None,
        });
    };
    let Some(order_id) = first
        .get("orderId")
        .and_then(Value::as_str)
        .filter(|id| is_safe_identifier(id))
    else {
        return Ok(BitgetOrderDispatchOutcome::Unknown {
            reason: "bitget_order_missing_order_id".to_owned(),
            rate_limit: None,
        });
    };
    if let Some(echo) = first
        .get("clientOid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        if echo != prepared.expected_client_oid {
            return Ok(BitgetOrderDispatchOutcome::Unknown {
                reason: "bitget_order_response_client_oid_mismatch".to_owned(),
                rate_limit: None,
            });
        }
    }
    let (requested_base_qty, requested_quote_amount) = match prepared.unit {
        BitgetOrderUnit::QuoteCoin => (None, Some(prepared.requested_qty)),
        BitgetOrderUnit::BaseCoin => (Some(prepared.requested_qty), None),
    };
    Ok(BitgetOrderDispatchOutcome::Accepted {
        order_id: order_id.to_owned(),
        client_oid: prepared.expected_client_oid.clone(),
        unit: prepared.unit,
        requested_base_qty,
        requested_quote_amount,
        attached_exits_pending: prepared.attached_exits_pending,
        used_uta_v3: prepared.used_uta_v3,
    })
}

pub(crate) fn parse_cancel_order_response(
    status: StatusCode,
    headers: &HeaderMap,
    raw_body: &[u8],
    prepared: &PreparedCancelWire,
) -> Result<BitgetCancelOutcome, BitgetWireError> {
    let env = unwrap_bitget_envelope(status, headers, raw_body)?;
    let Some(first) = first_data_object(&env.data) else {
        return Ok(BitgetCancelOutcome::Unknown {
            reason: "bitget_cancel_missing_data_object".to_owned(),
            rate_limit: None,
        });
    };
    let Some(order_id) = first
        .get("orderId")
        .and_then(Value::as_str)
        .filter(|id| is_safe_identifier(id))
    else {
        return Ok(BitgetCancelOutcome::Unknown {
            reason: "bitget_cancel_missing_order_id".to_owned(),
            rate_limit: None,
        });
    };
    if order_id != prepared.expected_order_id {
        return Ok(BitgetCancelOutcome::Unknown {
            reason: "bitget_cancel_response_order_id_mismatch".to_owned(),
            rate_limit: None,
        });
    }
    Ok(BitgetCancelOutcome::CancelPendingReconcile {
        order_id: order_id.to_owned(),
        used_uta_v3: prepared.used_uta_v3,
    })
}

pub(crate) fn uta_incompatibility_rejection(
    request: &BitgetNewOrderRequest,
) -> Option<BitgetOrderDispatchOutcome> {
    if request.margin_mode == BitgetMarginMode::Isolated {
        return Some(BitgetOrderDispatchOutcome::Rejected {
            code: "40085".to_owned(),
            msg: "bitget_uta_isolated_margin_unsupported".to_owned(),
            error_kind: BitgetErrorKind::UnifiedAccountMode,
        });
    }
    if request.tp_px.is_some() || request.sl_px.is_some() {
        return Some(BitgetOrderDispatchOutcome::Rejected {
            code: "40085".to_owned(),
            msg: "bitget_uta_attached_exits_unsupported".to_owned(),
            error_kind: BitgetErrorKind::UnifiedAccountMode,
        });
    }
    None
}

pub(crate) fn map_order_wire_error(err: BitgetWireError) -> BitgetOrderDispatchOutcome {
    match classify_write_wire_error(err) {
        WriteFailureClass::DefiniteReject {
            code,
            msg,
            error_kind,
        } => BitgetOrderDispatchOutcome::Rejected {
            code,
            msg,
            error_kind,
        },
        WriteFailureClass::Unknown { reason, rate_limit } => {
            BitgetOrderDispatchOutcome::Unknown { reason, rate_limit }
        }
    }
}

pub(crate) fn map_cancel_wire_error(err: BitgetWireError) -> BitgetCancelOutcome {
    match classify_write_wire_error(err) {
        WriteFailureClass::DefiniteReject {
            code,
            msg,
            error_kind,
        } => BitgetCancelOutcome::Rejected {
            code,
            msg,
            error_kind,
        },
        WriteFailureClass::Unknown { reason, rate_limit } => {
            BitgetCancelOutcome::Unknown { reason, rate_limit }
        }
    }
}
