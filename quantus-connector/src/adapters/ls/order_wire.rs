//! LS KR/US new-order wire serialization, post-serialization verification, and ACK parsing.
use qb_http_client::StatusCode;
use qb_types::time::UtcInstant;
use rust_decimal::Decimal;
use serde_json::{json, Value};

use crate::{
    adapters::ls::{
        errors::{classify_write_http_response, LsOrderError, LsWriteResponseVerdict},
        json::parse_json_reject_duplicate_keys,
        order::{LsNewOrderRequest, LsOrderDispatchOutcome, LsOrderReceipt},
        order_validate::ValidatedLsOrder,
        parse::{canonical_ls_order_id_val, parse_positive_decimal},
        types::LsOrderType,
    },
    core::Market,
    order::OrderSide,
};

pub(crate) const LS_KR_ORDER_PATH: &str = "/stock/order";
pub(crate) const LS_US_ORDER_PATH: &str = "/overseas-stock/order";
pub(crate) const LS_KR_ORDER_TR: &str = "CSPAT00601";
pub(crate) const LS_KR_CANCEL_TR: &str = "CSPAT00801";
pub(crate) const LS_US_ORDER_TR: &str = "COSAT00301";

pub(crate) struct PreparedLsOrderWire {
    pub(crate) market: Market,
    pub(crate) path: &'static str,
    pub(crate) tr_cd: &'static str,
    pub(crate) body: Vec<u8>,
    pub(crate) expected_symbol: String,
    pub(crate) expected_wire_symbol: String,
    pub(crate) expected_side_code: &'static str,
    pub(crate) expected_qty: u64,
    pub(crate) expected_kr_price_code: Option<&'static str>,
    pub(crate) expected_kr_price: u64,
    pub(crate) expected_us_mkt_code: Option<&'static str>,
    pub(crate) expected_us_price: Option<Decimal>,
    pub(crate) ord_dt: Option<String>,
}

/// Builds and post-serialization-verifies an LS KR (`CSPAT00601`) or US (`COSAT00301`) order wire.
pub(crate) fn serialize_and_verify_new_order(
    market: Market,
    request: &LsNewOrderRequest,
    econ: &ValidatedLsOrder,
) -> Result<PreparedLsOrderWire, LsOrderError> {
    let prepared = match market {
        Market::Kr => {
            let side_code = match request.side {
                OrderSide::Sell => "1",
                OrderSide::Buy => "2",
            };
            let price_code = request.order_type.as_kr_price_code();
            let wire_symbol = format!("A{}", econ.norm_symbol);
            let payload = json!({
                "CSPAT00601InBlock1": {
                    "IsuNo": wire_symbol,
                    "OrdQty": econ.qty_u64,
                    "OrdPrc": econ.kr_wire_price,
                    "BnsTpCode": side_code,
                    "OrdprcPtnCode": price_code,
                    "MgntrnCode": "000",
                    "LoanDt": "",
                    "OrdCndiTpCode": "0",
                    "MbrNo": "KRX",
                }
            });
            let body = serde_json::to_vec(&payload)
                .map_err(|_| LsOrderError::invalid_config("ls_order_serialize_failed"))?;
            PreparedLsOrderWire {
                market: Market::Kr,
                path: LS_KR_ORDER_PATH,
                tr_cd: LS_KR_ORDER_TR,
                body,
                expected_symbol: econ.norm_symbol.clone(),
                expected_wire_symbol: wire_symbol,
                expected_side_code: side_code,
                expected_qty: econ.qty_u64,
                expected_kr_price_code: Some(price_code),
                expected_kr_price: econ.kr_wire_price,
                expected_us_mkt_code: None,
                expected_us_price: None,
                ord_dt: None,
            }
        }
        Market::Us => {
            let side_code = match request.side {
                OrderSide::Sell => "01",
                OrderSide::Buy => "02",
            };
            let venue = econ
                .us_venue
                .ok_or_else(|| LsOrderError::pre_send_rejected("ls_us_venue_required"))?;
            let us_price = econ
                .us_wire_price
                .ok_or_else(|| LsOrderError::pre_send_rejected("ls_us_limit_price_required"))?;
            let mkt_code = venue.as_mkt_code();
            let sym_json = serde_json::to_string(&econ.norm_symbol)
                .map_err(|_| LsOrderError::invalid_config("ls_order_serialize_failed"))?;
            let price_token = us_price.normalize().to_string();
            let raw_json = format!(
                "{{\"COSAT00301InBlock1\":{{\"RecCnt\":1,\"OrdPtnCode\":\"{side_code}\",\"OrgOrdNo\":0,\"OrdMktCode\":\"{mkt_code}\",\"IsuNo\":{sym_json},\"OrdQty\":{},\"OvrsOrdPrc\":{price_token},\"OrdprcPtnCode\":\"00\",\"BrkTpCode\":\"\"}}}}",
                econ.qty_u64
            );
            PreparedLsOrderWire {
                market: Market::Us,
                path: LS_US_ORDER_PATH,
                tr_cd: LS_US_ORDER_TR,
                body: raw_json.into_bytes(),
                expected_symbol: econ.norm_symbol.clone(),
                expected_wire_symbol: econ.norm_symbol.clone(),
                expected_side_code: side_code,
                expected_qty: econ.qty_u64,
                expected_kr_price_code: None,
                expected_kr_price: 0,
                expected_us_mkt_code: Some(mkt_code),
                expected_us_price: Some(us_price),
                ord_dt: econ.ord_dt.clone(),
            }
        }
        Market::Crypto => return Err(LsOrderError::pre_send_rejected("unsupported_market")),
    };
    verify_new_order_wire(&prepared)?;
    Ok(prepared)
}

/// Re-parses serialized order wire bytes to prove exact path, TR, codes, blank `BrkTpCode`, and zero leaks.
pub(crate) fn verify_new_order_wire(prepared: &PreparedLsOrderWire) -> Result<(), LsOrderError> {
    let root = parse_json_reject_duplicate_keys(&prepared.body)
        .map_err(|_| LsOrderError::pre_send_rejected("ls_order_wire_verify_failed"))?;
    match prepared.market {
        Market::Kr => {
            let inp = root
                .get("CSPAT00601InBlock1")
                .and_then(Value::as_object)
                .ok_or_else(|| LsOrderError::pre_send_rejected("ls_kr_order_wire_missing_block"))?;
            if inp.contains_key("market_reference_price") {
                return Err(LsOrderError::pre_send_rejected(
                    "ls_order_wire_ref_price_leak",
                ));
            }
            let ok = prepared.path == LS_KR_ORDER_PATH
                && prepared.tr_cd == LS_KR_ORDER_TR
                && inp.get("IsuNo").and_then(Value::as_str)
                    == Some(prepared.expected_wire_symbol.as_str())
                && inp.get("OrdQty").and_then(Value::as_u64) == Some(prepared.expected_qty)
                && inp.get("OrdPrc").and_then(Value::as_u64) == Some(prepared.expected_kr_price)
                && inp.get("BnsTpCode").and_then(Value::as_str)
                    == Some(prepared.expected_side_code)
                && inp.get("OrdprcPtnCode").and_then(Value::as_str)
                    == prepared.expected_kr_price_code
                && inp.get("MgntrnCode").and_then(Value::as_str) == Some("000")
                && inp.get("OrdCndiTpCode").and_then(Value::as_str) == Some("0")
                && inp.get("MbrNo").and_then(Value::as_str) == Some("KRX");
            if !ok {
                return Err(LsOrderError::pre_send_rejected("ls_kr_order_wire_mismatch"));
            }
        }
        Market::Us => {
            let inp = root
                .get("COSAT00301InBlock1")
                .and_then(Value::as_object)
                .ok_or_else(|| LsOrderError::pre_send_rejected("ls_us_order_wire_missing_block"))?;
            if inp.contains_key("OrdDt") || inp.contains_key("market_reference_price") {
                return Err(LsOrderError::pre_send_rejected("ls_us_order_wire_leak"));
            }
            let wire_price = parse_positive_decimal(inp.get("OvrsOrdPrc"), "OvrsOrdPrc")
                .map_err(|_| LsOrderError::pre_send_rejected("ls_us_order_wire_price_invalid"))?;
            let ok = prepared.path == LS_US_ORDER_PATH
                && prepared.tr_cd == LS_US_ORDER_TR
                && inp.get("RecCnt").and_then(Value::as_u64) == Some(1)
                && inp.get("OrdPtnCode").and_then(Value::as_str)
                    == Some(prepared.expected_side_code)
                && inp.get("OrgOrdNo").and_then(Value::as_u64) == Some(0)
                && inp.get("OrdMktCode").and_then(Value::as_str) == prepared.expected_us_mkt_code
                && inp.get("IsuNo").and_then(Value::as_str)
                    == Some(prepared.expected_wire_symbol.as_str())
                && inp.get("OrdQty").and_then(Value::as_u64) == Some(prepared.expected_qty)
                && Some(wire_price) == prepared.expected_us_price
                && inp.get("OrdprcPtnCode").and_then(Value::as_str) == Some("00")
                && inp.get("BrkTpCode").and_then(Value::as_str) == Some("");
            if !ok {
                return Err(LsOrderError::pre_send_rejected("ls_us_order_wire_mismatch"));
            }
        }
        Market::Crypto => return Err(LsOrderError::pre_send_rejected("unsupported_market")),
    }
    Ok(())
}

pub(crate) fn parse_new_order_wire_response(
    status: StatusCode,
    raw_body: &[u8],
    prepared: &PreparedLsOrderWire,
    request: &LsNewOrderRequest,
    observed_at: UtcInstant,
) -> LsOrderDispatchOutcome {
    match classify_write_http_response(status, raw_body) {
        LsWriteResponseVerdict::Unknown { reason } => LsOrderDispatchOutcome::Unknown { reason },
        LsWriteResponseVerdict::Accepted(obj) => {
            let block_key = format!("{}OutBlock2", prepared.tr_cd);
            let Some(order_id) = obj
                .get(&block_key)
                .and_then(Value::as_object)
                .and_then(|blk| canonical_ls_order_id_val(blk.get("OrdNo")))
            else {
                return LsOrderDispatchOutcome::Unknown {
                    reason: "ls_order_missing_ord_no".to_owned(),
                };
            };
            let receipt_price = match request.order_type {
                LsOrderType::Limit => request.price.clone(),
                LsOrderType::Market => None,
            };
            LsOrderDispatchOutcome::Accepted(LsOrderReceipt {
                order_id,
                symbol: prepared.expected_symbol.clone(),
                market: prepared.market,
                side: request.side,
                order_type: request.order_type,
                quantity: request.quantity.clone(),
                price: receipt_price,
                ord_dt: prepared.ord_dt.clone(),
                observed_at,
            })
        }
    }
}
