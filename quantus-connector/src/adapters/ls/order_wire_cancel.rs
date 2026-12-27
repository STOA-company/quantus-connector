//! LS KR (`CSPAT00801`) and US (`COSAT00301` `08`) cancel wire serialization and ACK parsing.
use qb_http_client::StatusCode;
use qb_types::time::UtcInstant;
use serde_json::{json, Value};

use crate::{
    adapters::ls::{
        errors::{classify_write_http_response, LsOrderError, LsWriteResponseVerdict},
        json::parse_json_reject_duplicate_keys,
        order::LsCancelDispatchOutcome,
        order_validate::ValidatedLsCancel,
        order_wire::{LS_KR_CANCEL_TR, LS_KR_ORDER_PATH, LS_US_ORDER_PATH, LS_US_ORDER_TR},
        parse::canonical_ls_order_id_val,
    },
    core::Market,
};

pub(crate) struct PreparedLsCancelWire {
    pub(crate) market: Market,
    pub(crate) path: &'static str,
    pub(crate) tr_cd: &'static str,
    pub(crate) body: Vec<u8>,
    pub(crate) expected_symbol: String,
    pub(crate) expected_wire_symbol: String,
    pub(crate) expected_canonical_order_id: String,
    pub(crate) expected_original_order_no: u64,
    pub(crate) expected_qty: u64,
    pub(crate) expected_us_mkt_code: Option<&'static str>,
}

/// Builds and post-serialization-verifies an LS KR (`CSPAT00801`) or US (`COSAT00301` `08`) cancel.
pub(crate) fn serialize_and_verify_cancel_order(
    market: Market,
    validated: &ValidatedLsCancel,
) -> Result<PreparedLsCancelWire, LsOrderError> {
    let prepared = match market {
        Market::Kr => {
            let wire_symbol = format!("A{}", validated.norm_symbol);
            let payload = json!({
                "CSPAT00801InBlock1": {
                    "OrgOrdNo": validated.original_order_no,
                    "IsuNo": wire_symbol,
                    "OrdQty": validated.qty_u64,
                }
            });
            let body = serde_json::to_vec(&payload)
                .map_err(|_| LsOrderError::invalid_config("ls_cancel_serialize_failed"))?;
            PreparedLsCancelWire {
                market: Market::Kr,
                path: LS_KR_ORDER_PATH,
                tr_cd: LS_KR_CANCEL_TR,
                body,
                expected_symbol: validated.norm_symbol.clone(),
                expected_wire_symbol: wire_symbol,
                expected_canonical_order_id: validated.canonical_order_id.clone(),
                expected_original_order_no: validated.original_order_no,
                expected_qty: validated.qty_u64,
                expected_us_mkt_code: None,
            }
        }
        Market::Us => {
            let venue = validated
                .us_venue
                .ok_or_else(|| LsOrderError::pre_send_rejected("ls_us_venue_required"))?;
            let mkt_code = venue.as_mkt_code();
            let payload = json!({
                "COSAT00301InBlock1": {
                    "RecCnt": 1,
                    "OrdPtnCode": "08",
                    "OrgOrdNo": validated.original_order_no,
                    "OrdMktCode": mkt_code,
                    "IsuNo": validated.norm_symbol,
                    "OrdQty": validated.qty_u64,
                    "OvrsOrdPrc": 0,
                    "OrdprcPtnCode": "00",
                    "BrkTpCode": "",
                }
            });
            let body = serde_json::to_vec(&payload)
                .map_err(|_| LsOrderError::invalid_config("ls_cancel_serialize_failed"))?;
            PreparedLsCancelWire {
                market: Market::Us,
                path: LS_US_ORDER_PATH,
                tr_cd: LS_US_ORDER_TR,
                body,
                expected_symbol: validated.norm_symbol.clone(),
                expected_wire_symbol: validated.norm_symbol.clone(),
                expected_canonical_order_id: validated.canonical_order_id.clone(),
                expected_original_order_no: validated.original_order_no,
                expected_qty: validated.qty_u64,
                expected_us_mkt_code: Some(mkt_code),
            }
        }
        Market::Crypto => return Err(LsOrderError::pre_send_rejected("unsupported_market")),
    };
    verify_cancel_order_wire(&prepared)?;
    Ok(prepared)
}

pub(crate) fn verify_cancel_order_wire(
    prepared: &PreparedLsCancelWire,
) -> Result<(), LsOrderError> {
    let root = parse_json_reject_duplicate_keys(&prepared.body)
        .map_err(|_| LsOrderError::pre_send_rejected("ls_cancel_wire_verify_failed"))?;
    match prepared.market {
        Market::Kr => {
            let inp = root
                .get("CSPAT00801InBlock1")
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    LsOrderError::pre_send_rejected("ls_kr_cancel_wire_missing_block")
                })?;
            let ok = prepared.path == LS_KR_ORDER_PATH
                && prepared.tr_cd == LS_KR_CANCEL_TR
                && inp.get("OrgOrdNo").and_then(Value::as_u64)
                    == Some(prepared.expected_original_order_no)
                && inp.get("IsuNo").and_then(Value::as_str)
                    == Some(prepared.expected_wire_symbol.as_str())
                && inp.get("OrdQty").and_then(Value::as_u64) == Some(prepared.expected_qty);
            if !ok {
                return Err(LsOrderError::pre_send_rejected(
                    "ls_kr_cancel_wire_mismatch",
                ));
            }
        }
        Market::Us => {
            let inp = root
                .get("COSAT00301InBlock1")
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    LsOrderError::pre_send_rejected("ls_us_cancel_wire_missing_block")
                })?;
            let ok = prepared.path == LS_US_ORDER_PATH
                && prepared.tr_cd == LS_US_ORDER_TR
                && inp.get("RecCnt").and_then(Value::as_u64) == Some(1)
                && inp.get("OrdPtnCode").and_then(Value::as_str) == Some("08")
                && inp.get("OrgOrdNo").and_then(Value::as_u64)
                    == Some(prepared.expected_original_order_no)
                && inp.get("OrdMktCode").and_then(Value::as_str) == prepared.expected_us_mkt_code
                && inp.get("IsuNo").and_then(Value::as_str)
                    == Some(prepared.expected_wire_symbol.as_str())
                && inp.get("OrdQty").and_then(Value::as_u64) == Some(prepared.expected_qty)
                && inp.get("OvrsOrdPrc").and_then(Value::as_u64) == Some(0)
                && inp.get("OrdprcPtnCode").and_then(Value::as_str) == Some("00")
                && inp.get("BrkTpCode").and_then(Value::as_str) == Some("");
            if !ok {
                return Err(LsOrderError::pre_send_rejected(
                    "ls_us_cancel_wire_mismatch",
                ));
            }
        }
        Market::Crypto => return Err(LsOrderError::pre_send_rejected("unsupported_market")),
    }
    Ok(())
}

pub(crate) fn parse_cancel_wire_response(
    status: StatusCode,
    raw_body: &[u8],
    prepared: &PreparedLsCancelWire,
    quantity: &qb_types::Qty,
    observed_at: UtcInstant,
) -> LsCancelDispatchOutcome {
    match classify_write_http_response(status, raw_body) {
        LsWriteResponseVerdict::Unknown { reason } => LsCancelDispatchOutcome::Unknown { reason },
        LsWriteResponseVerdict::Accepted(obj) => {
            let block_key = format!("{}OutBlock2", prepared.tr_cd);
            let Some(cancel_id) = obj
                .get(&block_key)
                .and_then(Value::as_object)
                .and_then(|blk| canonical_ls_order_id_val(blk.get("OrdNo")))
            else {
                return LsCancelDispatchOutcome::Unknown {
                    reason: "ls_cancel_missing_ord_no".to_owned(),
                };
            };
            if cancel_id == prepared.expected_canonical_order_id {
                return LsCancelDispatchOutcome::Unknown {
                    reason: "ls_cancel_ack_reused_parent_order_id".to_owned(),
                };
            }
            LsCancelDispatchOutcome::CancelPendingReconcile {
                original_order_id: prepared.expected_canonical_order_id.clone(),
                cancel_order_id: cancel_id,
                symbol: prepared.expected_symbol.clone(),
                market: prepared.market,
                quantity: quantity.clone(),
                observed_at,
            }
        }
    }
}
