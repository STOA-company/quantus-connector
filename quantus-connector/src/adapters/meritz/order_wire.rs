//! Meritz KR/US write JSON payload serialization and strict `warn_cnfr_yn == "N"` verification.
use serde_json::{json, Value};

use crate::{
    adapters::meritz::{
        json::parse_json_reject_duplicate_keys, order_fingerprint::ValidatedMeritzOrderEcon,
        write_errors::MeritzOrderError,
    },
    core::Market,
    order::OrderSide,
};

pub(crate) const MERITZ_KR_LIMIT: &str = "01";
pub(crate) const MERITZ_US_LIMIT: &str = "01";
pub(crate) const MERITZ_KR_KRX: &str = "01";

pub(crate) struct PreparedMeritzWrite {
    pub(crate) path: &'static str,
    pub(crate) body: Vec<u8>,
}

pub(crate) fn serialize_new_order_wire(
    market: Market,
    side: OrderSide,
    econ: &ValidatedMeritzOrderEcon,
) -> Result<PreparedMeritzWrite, MeritzOrderError> {
    let (path, payload) = match market {
        Market::Kr => {
            let price_u64 = econ
                .kr_price_u64
                .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_invalid_order_price"))?;
            let path = match side {
                OrderSide::Buy => "/trading/v1/orders/buy",
                OrderSide::Sell => "/trading/v1/orders/sell",
            };
            let body = json!({
                "iscd": format!("A{}", econ.norm_symbol),
                "oder_unpr": price_u64,
                "odqt": econ.qty_u64,
                "oder_cls_code": MERITZ_KR_LIMIT,
                "oder_cond_cls_code": "0",
                "orgl_oder_no": 0,
                "whol_rctf_cncl_yn": "N",
                "warn_cnfr_yn": "N",
                "exch_kind_code": MERITZ_KR_KRX,
            });
            (path, body)
        }
        Market::Us => {
            let venue = econ
                .us_venue
                .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_us_venue_required"))?;
            let price_str = econ
                .us_price_wire
                .as_deref()
                .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_invalid_order_price"))?;
            let path = match side {
                OrderSide::Buy => "/trading/v1/overseas/orders/buy",
                OrderSide::Sell => "/trading/v1/overseas/orders/sell",
            };
            let body = json!({
                "ovrs_stck_symb_iscd": econ.norm_symbol,
                "ovrs_exch_vndr_idno": venue.as_order_vendor_code(),
                "oder_cls_code": MERITZ_US_LIMIT,
                "oder_cond_cls_code": "0",
                "odqt": econ.qty_u64,
                "ovrs_stck_oder_prc": price_str,
                "warn_cnfr_yn": "N",
            });
            (path, body)
        }
        Market::Crypto => return Err(MeritzOrderError::pre_send_rejected("unsupported_market")),
    };
    encode_and_verify_warn_n(path, &payload)
}

pub(crate) fn serialize_modify_wire(
    market: Market,
    orig_no_u64: u64,
    us_order_date: Option<&str>,
    econ: &ValidatedMeritzOrderEcon,
) -> Result<PreparedMeritzWrite, MeritzOrderError> {
    let (path, payload) = match market {
        Market::Kr => {
            let price_u64 = econ
                .kr_price_u64
                .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_invalid_order_price"))?;
            let body = json!({
                "iscd": format!("A{}", econ.norm_symbol),
                "oder_unpr": price_u64,
                "odqt": econ.qty_u64,
                "oder_cls_code": MERITZ_KR_LIMIT,
                "oder_cond_cls_code": "0",
                "orgl_oder_no": orig_no_u64,
                "whol_rctf_cncl_yn": "N",
                "warn_cnfr_yn": "N",
                "exch_kind_code": MERITZ_KR_KRX,
            });
            ("/trading/v1/orders/modify", body)
        }
        Market::Us => {
            let order_date = us_order_date.ok_or_else(|| {
                MeritzOrderError::pre_send_rejected("meritz_change_missing_order_date")
            })?;
            let price_str = econ
                .us_price_wire
                .as_deref()
                .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_invalid_order_price"))?;
            let body = json!({
                "oder_date": order_date,
                "orgl_oder_no": orig_no_u64,
                "oder_cls_code": MERITZ_US_LIMIT,
                "odqt": econ.qty_u64,
                "ovrs_stck_oder_prc": price_str,
                "oder_cond_cls_code": "0",
                "warn_cnfr_yn": "N",
            });
            ("/trading/v1/overseas/orders/modify", body)
        }
        Market::Crypto => return Err(MeritzOrderError::pre_send_rejected("unsupported_market")),
    };
    encode_and_verify_warn_n(path, &payload)
}

pub(crate) fn serialize_cancel_wire(
    market: Market,
    orig_no_u64: u64,
    norm_symbol: &str,
    qty_u64: u64,
    us_order_date: Option<&str>,
) -> Result<PreparedMeritzWrite, MeritzOrderError> {
    let (path, payload) = match market {
        Market::Kr => {
            let body = json!({
                "iscd": format!("A{norm_symbol}"),
                "oder_unpr": 0,
                "odqt": qty_u64,
                "oder_cond_cls_code": "0",
                "orgl_oder_no": orig_no_u64,
                "whol_rctf_cncl_yn": "N",
                "warn_cnfr_yn": "N",
                "exch_kind_code": MERITZ_KR_KRX,
            });
            ("/trading/v1/orders/cancel", body)
        }
        Market::Us => {
            let order_date = us_order_date.ok_or_else(|| {
                MeritzOrderError::pre_send_rejected("meritz_change_missing_order_date")
            })?;
            let body = json!({
                "oder_date": order_date,
                "orgl_oder_no": orig_no_u64,
                "oder_cls_code": MERITZ_US_LIMIT,
                "odqt": qty_u64,
                "warn_cnfr_yn": "N",
            });
            ("/trading/v1/overseas/orders/cancel", body)
        }
        Market::Crypto => return Err(MeritzOrderError::pre_send_rejected("unsupported_market")),
    };
    encode_and_verify_warn_n(path, &payload)
}

fn encode_and_verify_warn_n(
    path: &'static str,
    payload: &Value,
) -> Result<PreparedMeritzWrite, MeritzOrderError> {
    let bytes = serde_json::to_vec(payload)
        .map_err(|_| MeritzOrderError::invalid_config("meritz_write_serialize_failed"))?;
    let obj = parse_json_reject_duplicate_keys(&bytes).map_err(MeritzOrderError::invalid_config)?;
    if obj.get("warn_cnfr_yn").and_then(Value::as_str) != Some("N") {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_warn_cnfr_yn_must_be_n",
        ));
    }
    Ok(PreparedMeritzWrite { path, body: bytes })
}
