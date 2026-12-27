//! Official KB XLSX `_ORDER_LENGTHS` string contract validation and limit-price formatting.
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{adapters::kb::errors::KbOrderError, core::Market};

type FieldLimit = (&'static str, usize);

const KR_ORDER_LIMITS: &[FieldLimit] = &[
    ("mkt_tm_clsf", 1),
    ("is_cd", 12),
    ("ordr_q", 10),
    ("ordr_uprc", 9),
    ("ordr_ccd", 2),
    ("sor_ordr_ccd", 1),
];

const KR_CANCEL_LIMITS: &[FieldLimit] = &[
    ("is_cd", 12),
    ("ordr_q", 10),
    ("crct_clsf", 1),
    ("orgn_ordr_no", 10),
];

const US_ORDER_LIMITS: &[FieldLimit] = &[
    ("trd_dl_ccd", 2),
    ("is_cd", 12),
    ("frgn_ordr_typ_cd", 1),
    ("frgn_ordr_q", 18),
    ("frgn_ordr_prc_p4", 15),
];

const US_CANCEL_LIMITS: &[FieldLimit] = &[
    ("crct_cncl_clsf", 1),
    ("is_cd", 12),
    ("orgn_ordr_no", 10),
    ("frgn_ordr_prc_p4", 15),
];

/// Returns the official XLSX input field max-length contract for a KB order/cancel TR.
pub(crate) fn kb_order_length_limits(tr: &str) -> Option<&'static [FieldLimit]> {
    match tr {
        "ssam1801" | "ssam1802" => Some(KR_ORDER_LIMITS),
        "ssam1806" => Some(KR_CANCEL_LIMITS),
        "skam2101" => Some(US_ORDER_LIMITS),
        "skam2102" => Some(US_CANCEL_LIMITS),
        _ => None,
    }
}

/// Strictly validates an order/cancel `dataBody` against the official XLSX `_ORDER_LENGTHS`
/// contract: exact key set, non-blank strings, exact max length (never truncates!), and zero
/// `\r`/`\n`/control characters.
pub(crate) fn check_kb_order_lengths(
    tr: &str,
    data_body: &Map<String, Value>,
) -> Result<(), KbOrderError> {
    let Some(limits) = kb_order_length_limits(tr) else {
        return Err(KbOrderError::pre_send_rejected("kb_unknown_write_tr"));
    };
    if data_body.len() != limits.len() {
        return Err(KbOrderError::pre_send_rejected(
            "kb_order_field_contract_violation",
        ));
    }
    for &(key, max_len) in limits {
        let Some(text) = data_body.get(key).and_then(Value::as_str) else {
            return Err(KbOrderError::pre_send_rejected(
                "kb_order_field_contract_violation",
            ));
        };
        if text.is_empty()
            || text.trim().is_empty()
            || text.chars().count() > max_len
            || text.len() > max_len
            || text.bytes().any(|b| b < 0x20 || b == 0x7f)
        {
            return Err(KbOrderError::pre_send_rejected(
                "kb_order_field_contract_violation",
            ));
        }
    }
    Ok(())
}

/// Formats a positive limit price strictly per KB official precision and length bounds without
/// rounding or truncation:
/// - KR: integer won (scale == 0 after stripping insignificant zeroes), max 9 chars.
/// - US: max 4 fractional digits (`p4` after stripping insignificant zeroes), max 15 chars.
pub(crate) fn format_kb_limit_price(
    price: Decimal,
    market: Market,
) -> Result<String, KbOrderError> {
    if price <= Decimal::ZERO {
        return Err(KbOrderError::pre_send_rejected(
            "kb_limit_price_non_positive",
        ));
    }
    let normalized = price.normalize();
    let (max_scale, max_len) = match market {
        Market::Kr => (0_u32, 9_usize),
        Market::Us => (4_u32, 15_usize),
        Market::Crypto => {
            return Err(KbOrderError::pre_send_rejected("unsupported_market"));
        }
    };
    if normalized.scale() > max_scale {
        return Err(KbOrderError::pre_send_rejected(
            "kb_limit_price_precision_exceeded",
        ));
    }
    let rendered = normalized.to_string();
    if rendered.is_empty() || rendered.len() > max_len {
        return Err(KbOrderError::pre_send_rejected(
            "kb_limit_price_length_exceeded",
        ));
    }
    Ok(rendered)
}

/// Formats a positive whole-share quantity string within the TR's official digit budget
/// (`10` digits for KR, `18` digits for US), rejecting overflow without truncation.
pub(crate) fn format_kb_whole_qty(qty: u64, market: Market) -> Result<String, KbOrderError> {
    if qty == 0 {
        return Err(KbOrderError::pre_send_rejected(
            "kb_order_quantity_non_positive",
        ));
    }
    let max_len = match market {
        Market::Kr => 10_usize,
        Market::Us => 18_usize,
        Market::Crypto => {
            return Err(KbOrderError::pre_send_rejected("unsupported_market"));
        }
    };
    let rendered = qty.to_string();
    if rendered.len() > max_len {
        return Err(KbOrderError::pre_send_rejected(
            "kb_order_quantity_length_exceeded",
        ));
    }
    Ok(rendered)
}
