//! Strict NH order IDs and cash-order quantities.
use qb_types::Qty;
use rust_decimal::Decimal;

use super::read_parse::parse_order_number_str_preserving_zeros;
use crate::core::{parse_strict_decimal, Market};

/// Parses a prefixed NH order ID (`"mkt:<digits>"` for KR, `"us:<digits>"` for US), rejecting
/// surrounding whitespace, `"cancel:"`, `"itg:"`, or zero/malformed digits, and preserving leading zeros.
pub(crate) fn parse_prefixed_order_id(market: Market, raw: &str) -> Option<(String, u64)> {
    if raw.trim() != raw {
        return None;
    }
    let prefix = match market {
        Market::Kr => "mkt:",
        Market::Us => "us:",
        Market::Crypto => return None,
    };
    let rest = raw.strip_prefix(prefix)?;
    if rest.trim() != rest {
        return None;
    }
    let (digits, num) = parse_order_number_str_preserving_zeros(rest, 10)?;
    Some((format!("{prefix}{digits}"), num))
}

/// Parses a KR integrated order ID hint (`"itg:<1..=11 digits>"`), rejecting surrounding
/// whitespace, zero, and malformed digits, and preserving leading zeros.
pub(crate) fn parse_kr_itg_order_id(raw: &str) -> Option<(String, u64)> {
    if raw.trim() != raw {
        return None;
    }
    let rest = raw.strip_prefix("itg:")?;
    if rest.trim() != rest {
        return None;
    }
    let (digits, num) = parse_order_number_str_preserving_zeros(rest, 11)?;
    Some((format!("itg:{digits}"), num))
}

pub(crate) fn parse_positive_whole_qty(qty: &Qty, err_code: &str) -> Result<u64, String> {
    let dec = parse_strict_decimal(&qty.value()).ok_or_else(|| err_code.to_owned())?;
    if dec <= Decimal::ZERO || !dec.fract().is_zero() {
        return Err(err_code.to_owned());
    }
    u64::try_from(dec).map_err(|_| err_code.to_owned())
}
