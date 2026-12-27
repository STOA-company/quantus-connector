//! DBFI KR/US order & cancel wire serialization, post-serialization verification, and ACK parsing.
use qb_http_client::StatusCode;
use qb_types::time::UtcInstant;
use serde_json::{json, Value};

use crate::{
    adapters::dbfi::{
        errors::{classify_write_http_response, DbfiOrderError, DbfiWriteResponseVerdict},
        json::parse_json_reject_duplicate_keys,
        order::{
            DbfiCancelDispatchOutcome, DbfiNewOrderRequest, DbfiOrderDispatchOutcome,
            DbfiOrderReceipt,
        },
        order_validate::{ValidatedDbfiCancel, ValidatedDbfiOrder},
        read_parse::parse_positive_order_no_val,
        types::DbfiOrderType,
    },
    core::Market,
    order::OrderSide,
};

pub(crate) const DBFI_KR_ORDER_PATH: &str = "/api/v1/trading/kr-stock/order";
pub(crate) const DBFI_KR_CANCEL_PATH: &str = "/api/v1/trading/kr-stock/order-cancel";
pub(crate) const DBFI_US_ORDER_PATH: &str = "/api/v1/trading/overseas-stock/order";

pub(crate) struct PreparedDbfiOrderWire {
    pub(crate) market: Market,
    pub(crate) path: &'static str,
    pub(crate) body: Vec<u8>,
    pub(crate) expected_symbol: String,
    pub(crate) expected_side_code: &'static str,
    pub(crate) expected_qty: u64,
    pub(crate) expected_kr_price_code: Option<&'static str>,
    pub(crate) expected_kr_price: u64,
    pub(crate) expected_us_price: Option<String>,
}

pub(crate) struct PreparedDbfiCancelWire {
    pub(crate) market: Market,
    pub(crate) path: &'static str,
    pub(crate) body: Vec<u8>,
    pub(crate) expected_symbol: String,
    pub(crate) expected_original_order_no: u64,
    pub(crate) expected_qty: u64,
}

/// Builds and post-serialization-verifies a DBFI KR or US new order wire body.
pub(crate) fn serialize_and_verify_new_order(
    market: Market,
    request: &DbfiNewOrderRequest,
    econ: &ValidatedDbfiOrder,
) -> Result<PreparedDbfiOrderWire, DbfiOrderError> {
    let side_code = match request.side {
        OrderSide::Sell => "1",
        OrderSide::Buy => "2",
    };
    let prepared = match market {
        Market::Kr => {
            let price_code = request.order_type.as_kr_price_code();
            let payload = json!({
                "In": {
                    "IsuNo": econ.norm_symbol,
                    "OrdQty": econ.qty_u64,
                    "OrdPrc": econ.kr_wire_price,
                    "BnsTpCode": side_code,
                    "OrdprcPtnCode": price_code,
                    "MgntrnCode": "000",
                    "LoanDt": "00000000",
                    "OrdCndiTpCode": "0",
                    "TrchNo": 1,
                }
            });
            let body = serde_json::to_vec(&payload)
                .map_err(|_| DbfiOrderError::invalid_config("dbfi_order_serialize_failed"))?;
            PreparedDbfiOrderWire {
                market: Market::Kr,
                path: DBFI_KR_ORDER_PATH,
                body,
                expected_symbol: econ.norm_symbol.clone(),
                expected_side_code: side_code,
                expected_qty: econ.qty_u64,
                expected_kr_price_code: Some(price_code),
                expected_kr_price: econ.kr_wire_price,
                expected_us_price: None,
            }
        }
        Market::Us => {
            let us_price = econ
                .us_wire_price
                .as_ref()
                .ok_or_else(|| DbfiOrderError::pre_send_rejected("dbfi_us_limit_price_required"))?;
            let payload = json!({
                "In": {
                    "AstkIsuNo": econ.norm_symbol,
                    "AstkBnsTpCode": side_code,
                    "AstkOrdprcPtnCode": "1",
                    "AstkOrdCndiTpCode": "1",
                    "AstkOrdQty": econ.qty_u64,
                    "AstkOrdPrc": us_price,
                    "OrdTrdTpCode": "0",
                    "OrgOrdNo": 0,
                }
            });
            let body = serde_json::to_vec(&payload)
                .map_err(|_| DbfiOrderError::invalid_config("dbfi_order_serialize_failed"))?;
            PreparedDbfiOrderWire {
                market: Market::Us,
                path: DBFI_US_ORDER_PATH,
                body,
                expected_symbol: econ.norm_symbol.clone(),
                expected_side_code: side_code,
                expected_qty: econ.qty_u64,
                expected_kr_price_code: None,
                expected_kr_price: 0,
                expected_us_price: Some(us_price.clone()),
            }
        }
        Market::Crypto => return Err(DbfiOrderError::pre_send_rejected("unsupported_market")),
    };
    verify_new_order_wire(&prepared)?;
    Ok(prepared)
}

/// Re-parses serialized order wire bytes to prove exact path, code, price, and zero ref-price leak.
pub(crate) fn verify_new_order_wire(
    prepared: &PreparedDbfiOrderWire,
) -> Result<(), DbfiOrderError> {
    let root = parse_json_reject_duplicate_keys(&prepared.body)
        .map_err(|_| DbfiOrderError::pre_send_rejected("dbfi_order_wire_verify_failed"))?;
    let inp = root
        .get("In")
        .and_then(Value::as_object)
        .ok_or_else(|| DbfiOrderError::pre_send_rejected("dbfi_order_wire_missing_in"))?;
    if inp.contains_key("market_reference_price") {
        return Err(DbfiOrderError::pre_send_rejected(
            "dbfi_order_wire_ref_price_leak",
        ));
    }
    match prepared.market {
        Market::Kr => {
            let ok = prepared.path == DBFI_KR_ORDER_PATH
                && inp.get("IsuNo").and_then(Value::as_str)
                    == Some(prepared.expected_symbol.as_str())
                && inp.get("OrdQty").and_then(Value::as_u64) == Some(prepared.expected_qty)
                && inp.get("OrdPrc").and_then(Value::as_u64) == Some(prepared.expected_kr_price)
                && inp.get("BnsTpCode").and_then(Value::as_str)
                    == Some(prepared.expected_side_code)
                && inp.get("OrdprcPtnCode").and_then(Value::as_str)
                    == prepared.expected_kr_price_code;
            if !ok {
                return Err(DbfiOrderError::pre_send_rejected(
                    "dbfi_kr_order_wire_mismatch",
                ));
            }
        }
        Market::Us => {
            let ok = prepared.path == DBFI_US_ORDER_PATH
                && inp.get("AstkIsuNo").and_then(Value::as_str)
                    == Some(prepared.expected_symbol.as_str())
                && inp.get("AstkBnsTpCode").and_then(Value::as_str)
                    == Some(prepared.expected_side_code)
                && inp.get("AstkOrdprcPtnCode").and_then(Value::as_str) == Some("1")
                && inp.get("AstkOrdQty").and_then(Value::as_u64) == Some(prepared.expected_qty)
                && inp.get("AstkOrdPrc").and_then(Value::as_str)
                    == prepared.expected_us_price.as_deref()
                && inp.get("OrdTrdTpCode").and_then(Value::as_str) == Some("0")
                && inp.get("OrgOrdNo").and_then(Value::as_u64) == Some(0);
            if !ok {
                return Err(DbfiOrderError::pre_send_rejected(
                    "dbfi_us_order_wire_mismatch",
                ));
            }
        }
        Market::Crypto => return Err(DbfiOrderError::pre_send_rejected("unsupported_market")),
    }
    Ok(())
}

/// Builds and post-serialization-verifies a DBFI KR (`/order-cancel`) or US (`OrdTrdTpCode: "2"`) cancel.
pub(crate) fn serialize_and_verify_cancel_order(
    market: Market,
    validated: &ValidatedDbfiCancel,
) -> Result<PreparedDbfiCancelWire, DbfiOrderError> {
    let (path, payload) = match market {
        Market::Kr => (
            DBFI_KR_CANCEL_PATH,
            json!({
                "In": {
                    "OrgOrdNo": validated.original_order_no,
                    "IsuNo": validated.norm_symbol,
                    "OrdQty": validated.qty_u64,
                }
            }),
        ),
        Market::Us => (
            DBFI_US_ORDER_PATH,
            json!({
                "In": {
                    "AstkIsuNo": validated.norm_symbol,
                    "AstkBnsTpCode": "1",
                    "AstkOrdprcPtnCode": "1",
                    "AstkOrdCndiTpCode": "1",
                    "AstkOrdQty": validated.qty_u64,
                    "AstkOrdPrc": 0,
                    "OrdTrdTpCode": "2",
                    "OrgOrdNo": validated.original_order_no,
                }
            }),
        ),
        Market::Crypto => return Err(DbfiOrderError::pre_send_rejected("unsupported_market")),
    };
    let body = serde_json::to_vec(&payload)
        .map_err(|_| DbfiOrderError::invalid_config("dbfi_cancel_serialize_failed"))?;
    let prepared = PreparedDbfiCancelWire {
        market,
        path,
        body,
        expected_symbol: validated.norm_symbol.clone(),
        expected_original_order_no: validated.original_order_no,
        expected_qty: validated.qty_u64,
    };
    verify_cancel_order_wire(&prepared)?;
    Ok(prepared)
}

/// Re-parses serialized cancel wire bytes to prove KR separate path vs US cancel code `"2"`.
pub(crate) fn verify_cancel_order_wire(
    prepared: &PreparedDbfiCancelWire,
) -> Result<(), DbfiOrderError> {
    let root = parse_json_reject_duplicate_keys(&prepared.body)
        .map_err(|_| DbfiOrderError::pre_send_rejected("dbfi_cancel_wire_verify_failed"))?;
    let inp = root
        .get("In")
        .and_then(Value::as_object)
        .ok_or_else(|| DbfiOrderError::pre_send_rejected("dbfi_cancel_wire_missing_in"))?;
    match prepared.market {
        Market::Kr => {
            let ok = prepared.path == DBFI_KR_CANCEL_PATH
                && inp.get("OrgOrdNo").and_then(Value::as_u64)
                    == Some(prepared.expected_original_order_no)
                && inp.get("IsuNo").and_then(Value::as_str)
                    == Some(prepared.expected_symbol.as_str())
                && inp.get("OrdQty").and_then(Value::as_u64) == Some(prepared.expected_qty);
            if !ok {
                return Err(DbfiOrderError::pre_send_rejected(
                    "dbfi_kr_cancel_wire_mismatch",
                ));
            }
        }
        Market::Us => {
            let ok = prepared.path == DBFI_US_ORDER_PATH
                && inp.get("OrdTrdTpCode").and_then(Value::as_str) == Some("2")
                && inp.get("OrgOrdNo").and_then(Value::as_u64)
                    == Some(prepared.expected_original_order_no)
                && inp.get("AstkIsuNo").and_then(Value::as_str)
                    == Some(prepared.expected_symbol.as_str())
                && inp.get("AstkOrdQty").and_then(Value::as_u64) == Some(prepared.expected_qty)
                && inp.get("AstkOrdPrc").and_then(Value::as_u64) == Some(0);
            if !ok {
                return Err(DbfiOrderError::pre_send_rejected(
                    "dbfi_us_cancel_wire_mismatch",
                ));
            }
        }
        Market::Crypto => return Err(DbfiOrderError::pre_send_rejected("unsupported_market")),
    }
    Ok(())
}

pub(crate) fn parse_new_order_wire_response(
    status: StatusCode,
    raw_body: &[u8],
    market: Market,
    norm_symbol: &str,
    request: &DbfiNewOrderRequest,
    observed_at: UtcInstant,
) -> DbfiOrderDispatchOutcome {
    match classify_write_http_response(status, raw_body) {
        DbfiWriteResponseVerdict::Rejected { code } => DbfiOrderDispatchOutcome::Rejected { code },
        DbfiWriteResponseVerdict::Unknown { reason } => {
            DbfiOrderDispatchOutcome::Unknown { reason }
        }
        DbfiWriteResponseVerdict::Accepted(obj) => {
            let Some(order_no) = extract_ack_order_no(&obj) else {
                return DbfiOrderDispatchOutcome::Unknown {
                    reason: "dbfi_order_missing_ord_no".to_owned(),
                };
            };
            let receipt_price = match request.order_type {
                DbfiOrderType::Limit => request.price.clone(),
                DbfiOrderType::Market | DbfiOrderType::Close => None,
            };
            DbfiOrderDispatchOutcome::Accepted(DbfiOrderReceipt {
                order_id: order_no.to_string(),
                symbol: norm_symbol.to_owned(),
                market,
                side: request.side,
                order_type: request.order_type,
                quantity: request.quantity.clone(),
                price: receipt_price,
                observed_at,
            })
        }
    }
}

pub(crate) fn parse_cancel_wire_response(
    status: StatusCode,
    raw_body: &[u8],
    market: Market,
    original_order_no: u64,
    norm_symbol: &str,
    quantity: &qb_types::Qty,
    observed_at: UtcInstant,
) -> DbfiCancelDispatchOutcome {
    match classify_write_http_response(status, raw_body) {
        DbfiWriteResponseVerdict::Rejected { code } => DbfiCancelDispatchOutcome::Rejected { code },
        DbfiWriteResponseVerdict::Unknown { reason } => {
            DbfiCancelDispatchOutcome::Unknown { reason }
        }
        DbfiWriteResponseVerdict::Accepted(obj) => {
            let Some(cancel_no) = extract_ack_order_no(&obj) else {
                return DbfiCancelDispatchOutcome::Unknown {
                    reason: "dbfi_cancel_missing_ord_no".to_owned(),
                };
            };
            DbfiCancelDispatchOutcome::CancelPendingReconcile {
                original_order_id: original_order_no.to_string(),
                cancel_order_id: cancel_no.to_string(),
                symbol: norm_symbol.to_owned(),
                market,
                quantity: quantity.clone(),
                observed_at,
            }
        }
    }
}

fn extract_ack_order_no(obj: &serde_json::Map<String, Value>) -> Option<u64> {
    let target = obj.get("Out").and_then(Value::as_object).unwrap_or(obj);
    parse_positive_order_no_val(target.get("OrdNo").or_else(|| target.get("order_no")))
}
