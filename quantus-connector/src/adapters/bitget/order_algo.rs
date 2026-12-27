//! Linear Classic V2 wire builders & response parsers for TP/SL exits, margin mode, and leverage.
use qb_http_client::{header::HeaderMap, StatusCode};
use serde_json::{Map, Value};

use crate::{
    adapters::bitget::{
        errors::{unwrap_bitget_envelope, BitgetErrorKind},
        order::{
            BitgetAccountSettingOutcome, BitgetAlgoDispatchOutcome, BitgetAttachedExitRequest,
            BitgetCancelAlgoOrderRequest, BitgetCancelAlgoOutcome, BitgetOrderError,
            BitgetSetLeverageRequest, BitgetSetMarginModeRequest,
        },
        order_fingerprint::bitget_protection_client_oid,
        order_wire::{classify_write_wire_error, side_wire_str, WriteFailureClass},
        read_parse::first_data_object,
        types::{
            bitget_format_plain_decimal, bitget_is_valid_client_oid, BitgetMarginMode,
            BitgetPlanType, ParsedBitgetSymbol,
        },
    },
    core::is_safe_identifier,
};

pub(crate) const BITGET_MIX_PLACE_TPSL_PATH: &str = "/api/v2/mix/order/place-tpsl-order";
pub(crate) const BITGET_MIX_CANCEL_PLAN_PATH: &str = "/api/v2/mix/order/cancel-plan-order";
pub(crate) const BITGET_MIX_SET_MARGIN_MODE_PATH: &str = "/api/v2/mix/account/set-margin-mode";
pub(crate) const BITGET_MIX_SET_LEVERAGE_PATH: &str = "/api/v2/mix/account/set-leverage";

pub(crate) fn resolve_exit_client_oid(
    request: &BitgetAttachedExitRequest,
) -> Result<String, BitgetOrderError> {
    let cid = match request.client_oid.as_deref() {
        Some(explicit) => {
            if !bitget_is_valid_client_oid(explicit) {
                return Err(BitgetOrderError::pre_send_rejected(
                    "invalid_bitget_exit_client_oid",
                ));
            }
            explicit.to_owned()
        }
        None => bitget_protection_client_oid(
            &request.parent_client_oid,
            request.exit_kind,
            request.cumulative_filled_qty,
        ),
    };
    if cid == request.parent_client_oid {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_exit_client_oid_matches_parent",
        ));
    }
    Ok(cid)
}

pub(crate) fn serialize_place_tpsl(
    product_type: &str,
    parsed: &ParsedBitgetSymbol,
    request: &BitgetAttachedExitRequest,
    effective_client_oid: &str,
) -> Result<(String, BitgetPlanType), BitgetOrderError> {
    let plan_type = request.exit_kind.as_plan_type();
    let mut map = Map::new();
    map.insert(
        "productType".to_owned(),
        Value::String(product_type.to_owned()),
    );
    map.insert("symbol".to_owned(), Value::String(parsed.native.clone()));
    map.insert("marginCoin".to_owned(), Value::String("USDT".to_owned()));
    map.insert(
        "planType".to_owned(),
        Value::String(plan_type.as_wire_str().to_owned()),
    );
    map.insert(
        "triggerPrice".to_owned(),
        Value::String(bitget_format_plain_decimal(request.trigger_price)),
    );
    map.insert(
        "triggerType".to_owned(),
        Value::String("fill_price".to_owned()),
    );
    map.insert("executePrice".to_owned(), Value::String("0".to_owned()));
    map.insert(
        "holdSide".to_owned(),
        Value::String(side_wire_str(request.entry_side).to_owned()),
    );
    map.insert(
        "size".to_owned(),
        Value::String(bitget_format_plain_decimal(request.qty)),
    );
    map.insert(
        "clientOid".to_owned(),
        Value::String(effective_client_oid.to_owned()),
    );
    let raw = serde_json::to_string(&Value::Object(map))
        .map_err(|_| BitgetOrderError::pre_send_rejected("bitget_tpsl_serialize_failed"))?;
    Ok((raw, plan_type))
}

pub(crate) fn parse_place_tpsl_response(
    status: StatusCode,
    headers: &HeaderMap,
    raw_body: &[u8],
    expected_client_oid: &str,
    plan_type: BitgetPlanType,
) -> BitgetAlgoDispatchOutcome {
    let env = match unwrap_bitget_envelope(status, headers, raw_body) {
        Ok(env) => env,
        Err(err) => {
            return match classify_write_wire_error(err) {
                WriteFailureClass::DefiniteReject {
                    code,
                    msg,
                    error_kind,
                } => BitgetAlgoDispatchOutcome::Rejected {
                    code,
                    msg,
                    error_kind,
                },
                WriteFailureClass::Unknown { reason, rate_limit } => {
                    BitgetAlgoDispatchOutcome::Unknown { reason, rate_limit }
                }
            };
        }
    };
    let Some(algo_id) = first_data_object(&env.data)
        .and_then(|obj| obj.get("orderId"))
        .and_then(Value::as_str)
        .filter(|id| is_safe_identifier(id))
    else {
        return BitgetAlgoDispatchOutcome::Unknown {
            reason: "bitget_tpsl_missing_order_id".to_owned(),
            rate_limit: None,
        };
    };
    BitgetAlgoDispatchOutcome::Accepted {
        algo_id: algo_id.to_owned(),
        client_oid: expected_client_oid.to_owned(),
        plan_type,
    }
}

pub(crate) fn serialize_cancel_plan(
    product_type: &str,
    parsed: &ParsedBitgetSymbol,
    request: &BitgetCancelAlgoOrderRequest,
) -> Result<String, BitgetOrderError> {
    let mut item = Map::new();
    item.insert("orderId".to_owned(), Value::String(request.algo_id.clone()));
    let mut map = Map::new();
    map.insert(
        "productType".to_owned(),
        Value::String(product_type.to_owned()),
    );
    map.insert("symbol".to_owned(), Value::String(parsed.native.clone()));
    map.insert("marginCoin".to_owned(), Value::String("USDT".to_owned()));
    map.insert(
        "orderIdList".to_owned(),
        Value::Array(vec![Value::Object(item)]),
    );
    map.insert(
        "planType".to_owned(),
        Value::String(request.plan_type.as_wire_str().to_owned()),
    );
    serde_json::to_string(&Value::Object(map))
        .map_err(|_| BitgetOrderError::pre_send_rejected("bitget_cancel_plan_serialize_failed"))
}

/// Inspects BOTH `successList` and `failureList` per-item acks.
pub(crate) fn parse_cancel_plan_response(
    status: StatusCode,
    headers: &HeaderMap,
    raw_body: &[u8],
    expected_algo_id: &str,
) -> BitgetCancelAlgoOutcome {
    let env = match unwrap_bitget_envelope(status, headers, raw_body) {
        Ok(env) => env,
        Err(err) => {
            return match classify_write_wire_error(err) {
                WriteFailureClass::DefiniteReject {
                    code,
                    msg,
                    error_kind,
                } => BitgetCancelAlgoOutcome::Rejected {
                    code,
                    msg,
                    error_kind,
                },
                WriteFailureClass::Unknown { reason, rate_limit } => {
                    BitgetCancelAlgoOutcome::Unknown { reason, rate_limit }
                }
            };
        }
    };
    let Some(ack) = first_data_object(&env.data) else {
        return BitgetCancelAlgoOutcome::Unknown {
            reason: "bitget_cancel_plan_missing_ack".to_owned(),
            rate_limit: None,
        };
    };
    let in_success = ack
        .get("successList")
        .and_then(Value::as_array)
        .is_some_and(|list| list_contains_order_id(list, expected_algo_id));
    let failure_item = ack
        .get("failureList")
        .and_then(Value::as_array)
        .and_then(|list| find_order_id_item(list, expected_algo_id));
    if let Some(fail_obj) = failure_item {
        let err_code = fail_obj
            .get("errorCode")
            .and_then(Value::as_str)
            .unwrap_or("cancel_item_rejected")
            .to_owned();
        let err_msg = fail_obj
            .get("errorMsg")
            .and_then(Value::as_str)
            .unwrap_or("cancel_item_rejected")
            .to_owned();
        return BitgetCancelAlgoOutcome::Unknown {
            reason: format!("bitget_cancel_plan_item_failed:{err_code}:{err_msg}"),
            rate_limit: None,
        };
    }
    if in_success {
        return BitgetCancelAlgoOutcome::CancelPendingReconcile {
            algo_id: expected_algo_id.to_owned(),
        };
    }
    BitgetCancelAlgoOutcome::Unknown {
        reason: "bitget_cancel_plan_id_unacknowledged".to_owned(),
        rate_limit: None,
    }
}

fn list_contains_order_id(list: &[Value], expected: &str) -> bool {
    find_order_id_item(list, expected).is_some()
}

fn find_order_id_item<'a>(list: &'a [Value], expected: &str) -> Option<&'a Map<String, Value>> {
    list.iter()
        .filter_map(Value::as_object)
        .find(|item| item.get("orderId").and_then(Value::as_str) == Some(expected))
}

pub(crate) fn serialize_set_margin_mode(
    product_type: &str,
    parsed: &ParsedBitgetSymbol,
    request: &BitgetSetMarginModeRequest,
) -> Result<String, BitgetOrderError> {
    let mut map = Map::new();
    map.insert("symbol".to_owned(), Value::String(parsed.native.clone()));
    map.insert(
        "productType".to_owned(),
        Value::String(product_type.to_owned()),
    );
    map.insert("marginCoin".to_owned(), Value::String("USDT".to_owned()));
    map.insert(
        "marginMode".to_owned(),
        Value::String(request.margin_mode.as_wire_str().to_owned()),
    );
    serde_json::to_string(&Value::Object(map))
        .map_err(|_| BitgetOrderError::pre_send_rejected("bitget_margin_mode_serialize_failed"))
}

pub(crate) fn serialize_set_leverage(
    product_type: &str,
    parsed: &ParsedBitgetSymbol,
    request: &BitgetSetLeverageRequest,
) -> Result<String, BitgetOrderError> {
    let mut map = Map::new();
    map.insert("symbol".to_owned(), Value::String(parsed.native.clone()));
    map.insert(
        "productType".to_owned(),
        Value::String(product_type.to_owned()),
    );
    map.insert("marginCoin".to_owned(), Value::String("USDT".to_owned()));
    map.insert(
        "leverage".to_owned(),
        Value::String(bitget_format_plain_decimal(request.leverage)),
    );
    if let Some(side) = request.hold_side {
        map.insert(
            "holdSide".to_owned(),
            Value::String(side.as_wire_str().to_owned()),
        );
    }
    serde_json::to_string(&Value::Object(map))
        .map_err(|_| BitgetOrderError::pre_send_rejected("bitget_leverage_serialize_failed"))
}

pub(crate) fn parse_account_setting_response(
    status: StatusCode,
    headers: &HeaderMap,
    raw_body: &[u8],
    canonical_symbol: &str,
    expected_margin_mode: BitgetMarginMode,
) -> BitgetAccountSettingOutcome {
    match unwrap_bitget_envelope(status, headers, raw_body) {
        Ok(env) => {
            let actual = first_data_object(&env.data)
                .and_then(|obj| obj.get("marginMode"))
                .and_then(Value::as_str)
                .and_then(BitgetMarginMode::parse_wire);
            match actual {
                Some(mode) if mode == expected_margin_mode => {
                    BitgetAccountSettingOutcome::Applied {
                        symbol: canonical_symbol.to_owned(),
                    }
                }
                Some(mode) => BitgetAccountSettingOutcome::Unknown {
                    reason: format!(
                        "bitget_setting_margin_mode_mismatch:expected_{}_got_{}",
                        expected_margin_mode.as_wire_str(),
                        mode.as_wire_str()
                    ),
                    rate_limit: None,
                },
                None => BitgetAccountSettingOutcome::Unknown {
                    reason: "bitget_setting_missing_margin_mode".to_owned(),
                    rate_limit: None,
                },
            }
        }
        Err(err) => {
            if err.kind == BitgetErrorKind::RateLimited {
                return BitgetAccountSettingOutcome::Unknown {
                    reason: err.reason,
                    rate_limit: err.rate_limit.map(|b| *b),
                };
            }
            match classify_write_wire_error(err) {
                WriteFailureClass::DefiniteReject {
                    code,
                    msg,
                    error_kind,
                } => BitgetAccountSettingOutcome::Rejected {
                    code,
                    msg,
                    error_kind,
                },
                WriteFailureClass::Unknown { reason, rate_limit } => {
                    BitgetAccountSettingOutcome::Unknown { reason, rate_limit }
                }
            }
        }
    }
}

pub(crate) fn check_current_margin_mode(
    observed: qb_types::Observed<crate::adapters::bitget::types::BitgetLeverageSnapshot>,
    expected: BitgetMarginMode,
) -> Result<(), BitgetOrderError> {
    match observed {
        qb_types::Observed::Known(snap) if snap.margin_mode == Some(expected) => Ok(()),
        qb_types::Observed::Known(snap) => {
            let reason = match snap.margin_mode {
                Some(actual) => format!(
                    "bitget_leverage_margin_mode_mismatch:expected_{}_current_{}",
                    expected.as_wire_str(),
                    actual.as_wire_str()
                ),
                None => "bitget_leverage_margin_mode_unknown".to_owned(),
            };
            Err(BitgetOrderError::pre_send_rejected(reason))
        }
        qb_types::Observed::Unknown { reason } => Err(BitgetOrderError::pre_send_rejected(
            format!("bitget_leverage_margin_mode_unverified:{reason}"),
        )),
    }
}
