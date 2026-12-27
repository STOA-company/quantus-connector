//! NH KR/US order & cancel wire serialization and post-serialization verification.
use serde_json::{json, Map, Value};

use crate::{
    adapters::nh::{
        env::NhKrVenue,
        errors::NhOrderError,
        json::{parse_json_reject_duplicate_keys, NhJson},
        order::NhNewOrderRequest,
        order_fingerprint::effective_kr_venue,
        order_validate::{ValidatedNhCancel, ValidatedNhOrder},
    },
    core::Market,
    order::OrderSide,
};

pub(crate) const NH_KR_BUY_PATH: &str = "/krstock/order/v1/cashBuy";
pub(crate) const NH_KR_SELL_PATH: &str = "/krstock/order/v1/cashSell";
pub(crate) const NH_KR_CANCEL_PATH: &str = "/krstock/order/v1/cancel";
pub(crate) const NH_US_BUY_PATH: &str = "/gbstock/order/v1/buy";
pub(crate) const NH_US_SELL_PATH: &str = "/gbstock/order/v1/sell";
pub(crate) const NH_US_CANCEL_PATH: &str = "/gbstock/order/v1/cancel";

pub(crate) struct PreparedNhOrderWire {
    pub(crate) market: Market,
    pub(crate) side: OrderSide,
    pub(crate) path: &'static str,
    pub(crate) body: Vec<u8>,
    pub(crate) expected_account: String,
    pub(crate) expected_symbol: String,
    pub(crate) expected_qty: u64,
    pub(crate) expected_kr_venue: Option<NhKrVenue>,
    pub(crate) expected_kr_price: u64,
    pub(crate) expected_kr_amt: u64,
    pub(crate) expected_us_price: Option<String>,
}

pub(crate) struct PreparedNhCancelWire {
    pub(crate) market: Market,
    pub(crate) path: &'static str,
    pub(crate) body: Vec<u8>,
    pub(crate) expected_account: String,
    pub(crate) expected_symbol: String,
    pub(crate) expected_original_order_id: String,
    pub(crate) expected_original_order_no: u64,
    pub(crate) expected_qty: u64,
}

/// Builds and post-serialization-verifies an NH KR or US cash limit order wire body.
pub(crate) fn serialize_and_verify_new_order(
    market: Market,
    account_no: &str,
    request: &NhNewOrderRequest,
    econ: &ValidatedNhOrder,
) -> Result<PreparedNhOrderWire, NhOrderError> {
    let prepared = match market {
        Market::Kr => build_kr_order_wire(account_no, request, econ)?,
        Market::Us => build_us_order_wire(account_no, request, econ)?,
        Market::Crypto => return Err(NhOrderError::pre_send_rejected("unsupported_market")),
    };
    verify_new_order_wire(&prepared)?;
    Ok(prepared)
}

fn build_kr_order_wire(
    account_no: &str,
    request: &NhNewOrderRequest,
    econ: &ValidatedNhOrder,
) -> Result<PreparedNhOrderWire, NhOrderError> {
    let approved_venue = effective_kr_venue(request.kr_venue);
    let kr_venue = econ
        .kr_venue
        .ok_or_else(|| NhOrderError::pre_send_rejected("nh_kr_venue_missing"))?;
    if kr_venue != approved_venue {
        return Err(NhOrderError::pre_send_rejected(
            "nh_kr_venue_approval_mismatch",
        ));
    }
    let path = match request.side {
        OrderSide::Buy => NH_KR_BUY_PATH,
        OrderSide::Sell => NH_KR_SELL_PATH,
    };
    let payload = json!({
        "Input_0": {
            "act_no": account_no,
            "iem_cd": econ.norm_symbol,
            "orr_qty": econ.qty_u64,
            "orr_pr": econ.kr_wire_price,
            "orr_amt": econ.kr_wire_amt,
            "nmn_pr_tp_cd": "01",
            "orr_cnd_dit_cd": "00",
            "ssl_nmn_pr_dit_cd": "00",
            "rmt_mkt_cd": kr_venue.as_wire_str(),
            "sor_mkt_sli_yn": "N",
        }
    });
    let body = serde_json::to_vec(&payload)
        .map_err(|_| NhOrderError::invalid_config("nh_order_serialize_failed"))?;
    Ok(PreparedNhOrderWire {
        market: Market::Kr,
        side: request.side,
        path,
        body,
        expected_account: account_no.to_owned(),
        expected_symbol: econ.norm_symbol.clone(),
        expected_qty: econ.qty_u64,
        expected_kr_venue: Some(kr_venue),
        expected_kr_price: econ.kr_wire_price,
        expected_kr_amt: econ.kr_wire_amt,
        expected_us_price: None,
    })
}

fn build_us_order_wire(
    account_no: &str,
    request: &NhNewOrderRequest,
    econ: &ValidatedNhOrder,
) -> Result<PreparedNhOrderWire, NhOrderError> {
    let us_price = econ
        .us_wire_price
        .as_ref()
        .ok_or_else(|| NhOrderError::pre_send_rejected("nh_us_limit_price_required"))?;
    let path = match request.side {
        OrderSide::Buy => NH_US_BUY_PATH,
        OrderSide::Sell => NH_US_SELL_PATH,
    };
    let mut input_0 = Map::new();
    input_0.insert("act_no".to_owned(), json!(account_no));
    input_0.insert("fc_sec_trd_nat_cd".to_owned(), json!("200"));
    input_0.insert("iem_cd".to_owned(), json!(econ.norm_symbol));
    input_0.insert("orr_qty".to_owned(), json!(econ.qty_u64));
    input_0.insert("fc_orr_uit_pr".to_owned(), json!(us_price));
    input_0.insert("ahi_nmn_pr_tp_cd".to_owned(), json!("00"));
    if request.side == OrderSide::Buy {
        input_0.insert("wtm_cur_knd_cd".to_owned(), json!("1"));
    }
    let body = serde_json::to_vec(&json!({ "Input_0": Value::Object(input_0) }))
        .map_err(|_| NhOrderError::invalid_config("nh_order_serialize_failed"))?;
    Ok(PreparedNhOrderWire {
        market: Market::Us,
        side: request.side,
        path,
        body,
        expected_account: account_no.to_owned(),
        expected_symbol: econ.norm_symbol.clone(),
        expected_qty: econ.qty_u64,
        expected_kr_venue: None,
        expected_kr_price: 0,
        expected_kr_amt: 0,
        expected_us_price: Some(us_price.clone()),
    })
}

/// Re-parses serialized NH order wire bytes to verify path, account, symbol, price, and US buy/sell fields.
pub(crate) fn verify_new_order_wire(prepared: &PreparedNhOrderWire) -> Result<(), NhOrderError> {
    let root = parse_json_reject_duplicate_keys(&prepared.body)
        .map_err(|_| NhOrderError::pre_send_rejected("nh_order_wire_verify_failed"))?;
    let inp = root
        .get("Input_0")
        .and_then(NhJson::as_object)
        .ok_or_else(|| NhOrderError::pre_send_rejected("nh_order_wire_missing_input_0"))?;
    match prepared.market {
        Market::Kr => {
            let expected_path = match prepared.side {
                OrderSide::Buy => NH_KR_BUY_PATH,
                OrderSide::Sell => NH_KR_SELL_PATH,
            };
            let ok = prepared.path == expected_path
                && inp.get("act_no").and_then(NhJson::as_str)
                    == Some(prepared.expected_account.as_str())
                && inp.get("iem_cd").and_then(NhJson::as_str)
                    == Some(prepared.expected_symbol.as_str())
                && inp.get("orr_qty").and_then(NhJson::as_u64) == Some(prepared.expected_qty)
                && inp.get("orr_pr").and_then(NhJson::as_u64) == Some(prepared.expected_kr_price)
                && inp.get("orr_amt").and_then(NhJson::as_u64) == Some(prepared.expected_kr_amt)
                && inp.get("nmn_pr_tp_cd").and_then(NhJson::as_str) == Some("01")
                && inp.get("rmt_mkt_cd").and_then(NhJson::as_str)
                    == prepared.expected_kr_venue.map(NhKrVenue::as_wire_str);
            if !ok {
                return Err(NhOrderError::pre_send_rejected("nh_kr_order_wire_mismatch"));
            }
        }
        Market::Us => {
            let expected_path = match prepared.side {
                OrderSide::Buy => NH_US_BUY_PATH,
                OrderSide::Sell => NH_US_SELL_PATH,
            };
            let margin_ok = match prepared.side {
                OrderSide::Buy => inp.get("wtm_cur_knd_cd").and_then(NhJson::as_str) == Some("1"),
                OrderSide::Sell => !inp.contains_key("wtm_cur_knd_cd"),
            };
            let ok = prepared.path == expected_path
                && margin_ok
                && inp.get("act_no").and_then(NhJson::as_str)
                    == Some(prepared.expected_account.as_str())
                && inp.get("fc_sec_trd_nat_cd").and_then(NhJson::as_str) == Some("200")
                && inp.get("iem_cd").and_then(NhJson::as_str)
                    == Some(prepared.expected_symbol.as_str())
                && inp.get("orr_qty").and_then(NhJson::as_u64) == Some(prepared.expected_qty)
                && inp.get("fc_orr_uit_pr").and_then(NhJson::as_str)
                    == prepared.expected_us_price.as_deref()
                && inp.get("ahi_nmn_pr_tp_cd").and_then(NhJson::as_str) == Some("00");
            if !ok {
                return Err(NhOrderError::pre_send_rejected("nh_us_order_wire_mismatch"));
            }
        }
        Market::Crypto => return Err(NhOrderError::pre_send_rejected("unsupported_market")),
    }
    Ok(())
}

/// Builds and post-serialization-verifies an NH KR or US cancel wire body.
pub(crate) fn serialize_and_verify_cancel_order(
    market: Market,
    account_no: &str,
    validated: &ValidatedNhCancel,
) -> Result<PreparedNhCancelWire, NhOrderError> {
    let (path, payload) = match market {
        Market::Kr => (
            NH_KR_CANCEL_PATH,
            json!({
                "Input_0": {
                    "act_no": account_no,
                    "org_mkt_orr_no": validated.original_order_no,
                    "all_pat_dit_cd": "2",
                    "iem_cd": validated.norm_symbol,
                    "cor_qty": validated.qty_u64,
                }
            }),
        ),
        Market::Us => (
            NH_US_CANCEL_PATH,
            json!({
                "Input_0": {
                    "act_no": account_no,
                    "org_orr_no": validated.original_order_no,
                    "fc_sec_trd_nat_cd": "200",
                    "iem_cd": validated.norm_symbol,
                    "can_qty": validated.qty_u64,
                    "all_pat_dit_cd": "2",
                }
            }),
        ),
        Market::Crypto => return Err(NhOrderError::pre_send_rejected("unsupported_market")),
    };
    let body = serde_json::to_vec(&payload)
        .map_err(|_| NhOrderError::invalid_config("nh_cancel_serialize_failed"))?;
    let prepared = PreparedNhCancelWire {
        market,
        path,
        body,
        expected_account: account_no.to_owned(),
        expected_symbol: validated.norm_symbol.clone(),
        expected_original_order_id: validated.exact_order_id.clone(),
        expected_original_order_no: validated.original_order_no,
        expected_qty: validated.qty_u64,
    };
    verify_cancel_order_wire(&prepared)?;
    Ok(prepared)
}

/// Re-parses serialized NH cancel wire bytes to verify exact path, original order number, and qty.
pub(crate) fn verify_cancel_order_wire(
    prepared: &PreparedNhCancelWire,
) -> Result<(), NhOrderError> {
    let root = parse_json_reject_duplicate_keys(&prepared.body)
        .map_err(|_| NhOrderError::pre_send_rejected("nh_cancel_wire_verify_failed"))?;
    let inp = root
        .get("Input_0")
        .and_then(NhJson::as_object)
        .ok_or_else(|| NhOrderError::pre_send_rejected("nh_cancel_wire_missing_input_0"))?;
    let base_ok = inp.get("act_no").and_then(NhJson::as_str)
        == Some(prepared.expected_account.as_str())
        && inp.get("iem_cd").and_then(NhJson::as_str) == Some(prepared.expected_symbol.as_str())
        && inp.get("all_pat_dit_cd").and_then(NhJson::as_str) == Some("2");
    match prepared.market {
        Market::Kr => {
            let ok = base_ok
                && prepared.path == NH_KR_CANCEL_PATH
                && inp.get("org_mkt_orr_no").and_then(NhJson::as_u64)
                    == Some(prepared.expected_original_order_no)
                && inp.get("cor_qty").and_then(NhJson::as_u64) == Some(prepared.expected_qty);
            if !ok {
                return Err(NhOrderError::pre_send_rejected(
                    "nh_kr_cancel_wire_mismatch",
                ));
            }
        }
        Market::Us => {
            let ok = base_ok
                && prepared.path == NH_US_CANCEL_PATH
                && inp.get("fc_sec_trd_nat_cd").and_then(NhJson::as_str) == Some("200")
                && inp.get("org_orr_no").and_then(NhJson::as_u64)
                    == Some(prepared.expected_original_order_no)
                && inp.get("can_qty").and_then(NhJson::as_u64) == Some(prepared.expected_qty);
            if !ok {
                return Err(NhOrderError::pre_send_rejected(
                    "nh_us_cancel_wire_mismatch",
                ));
            }
        }
        Market::Crypto => return Err(NhOrderError::pre_send_rejected("unsupported_market")),
    }
    Ok(())
}
