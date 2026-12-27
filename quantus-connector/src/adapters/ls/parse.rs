//! Strict LS Securities order-ID canonicalization, symbol, date, account, and decimal parsers.
use qb_types::{Currency, Money, Price, Qty};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::core::{parse_strict_decimal, Market};

/// Canonicalizes an LS order number into a strictly positive ASCII decimal string with leading
/// zeros stripped (e.g. `"0008901"` -> `"8901"`).
///
/// Rejects empty strings, surrounding whitespace, zero (`"0"`, `"0000"`), negative signs,
/// non-ASCII digits, decimals, and values overflowing `u64`.
pub fn canonical_ls_order_id(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.len() > 20 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let num = raw.parse::<u64>().ok().filter(|&n| n > 0)?;
    Some(num.to_string())
}

/// Extracts and canonicalizes a strictly positive LS order number from a JSON string or integer.
pub(crate) fn canonical_ls_order_id_val(raw: Option<&Value>) -> Option<String> {
    match raw {
        Some(Value::Number(num)) => num.as_u64().filter(|&n| n > 0).map(|n| n.to_string()),
        Some(Value::String(s)) => canonical_ls_order_id(s),
        Some(Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_)) | None => None,
    }
}

/// Parses optional parent order number (`None`/`null`/`0`/`""`/`"0000"` => `Ok(None)`).
pub(crate) fn parse_optional_parent_order_id(
    raw: Option<&Value>,
) -> Result<Option<String>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(num)) => match num.as_u64() {
            Some(0) => Ok(None),
            Some(n) => Ok(Some(n.to_string())),
            None => Err("ls_invalid_org_ord_no".to_owned()),
        },
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed.len() > 20 || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return Err("ls_invalid_org_ord_no".to_owned());
            }
            let num = trimmed
                .parse::<u64>()
                .map_err(|_| "ls_invalid_org_ord_no".to_owned())?;
            Ok((num > 0).then(|| num.to_string()))
        }
        Some(Value::Bool(_) | Value::Array(_) | Value::Object(_)) => {
            Err("ls_invalid_org_ord_no".to_owned())
        }
    }
}

/// Normalizes a KR stock symbol (optional leading `'A'` + exactly 6 ASCII digits).
pub(crate) fn normalize_kr_symbol(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let code = trimmed.strip_prefix('A').unwrap_or(trimmed);
    if code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()) {
        Some(code.to_owned())
    } else {
        None
    }
}

/// Validates a caller-supplied KR stock symbol (no surrounding whitespace).
pub(crate) fn normalize_kr_input_symbol(raw: &str) -> Option<String> {
    if raw.trim() != raw {
        return None;
    }
    normalize_kr_symbol(raw)
}

/// Validates an LS US equity symbol matching `[A-Z][A-Z0-9.-]{0,15}`.
pub(crate) fn is_valid_us_symbol(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() > 16 {
        return false;
    }
    let Some((first, rest)) = bytes.split_first() else {
        return false;
    };
    first.is_ascii_uppercase()
        && rest
            .iter()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
}

pub(crate) fn normalize_input_symbol(market: Market, raw: &str) -> Option<String> {
    match market {
        Market::Kr => normalize_kr_input_symbol(raw),
        Market::Us => is_valid_us_symbol(raw).then(|| raw.to_owned()),
        Market::Crypto => None,
    }
}

/// Normalizes an account number for wire `AcntNo` comparison by trimming and removing hyphens.
pub(crate) fn normalize_account_no(raw: &str) -> String {
    raw.trim().replace('-', "")
}

/// Validates an explicit `YYYYMMDD` trading date with calendar month-length checking.
pub(crate) fn is_valid_yyyymmdd(raw: &str) -> bool {
    if raw.len() != 8 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Some(year) = raw.get(0..4).and_then(|s| s.parse::<u32>().ok()) else {
        return false;
    };
    let Some(month) = raw.get(4..6).and_then(|s| s.parse::<u32>().ok()) else {
        return false;
    };
    let Some(day) = raw.get(6..8).and_then(|s| s.parse::<u32>().ok()) else {
        return false;
    };
    if !(2000..=2100).contains(&year) || !(1..=12).contains(&month) || day == 0 {
        return false;
    }
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => return false,
    };
    day <= max_day
}

pub(crate) fn currency_for_market(market: Market) -> Result<Currency, String> {
    match market {
        Market::Kr => Currency::new("KRW").map_err(|_| "invalid_krw".to_owned()),
        Market::Us => Currency::new("USD").map_err(|_| "invalid_usd".to_owned()),
        Market::Crypto => Err("unsupported_market".to_owned()),
    }
}

/// Parses a strict non-negative decimal from a JSON string or JSON number (zero float types).
pub(crate) fn parse_non_negative_decimal(
    raw: Option<&Value>,
    field: &str,
) -> Result<Decimal, String> {
    let dec = match raw {
        Some(Value::String(text)) => parse_strict_decimal(text.trim())
            .ok_or_else(|| format!("ls_invalid_decimal_{field}"))?,
        Some(Value::Number(num)) => {
            let rendered = num.to_string();
            parse_strict_decimal(&rendered).ok_or_else(|| format!("ls_invalid_number_{field}"))?
        }
        Some(Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_)) | None => {
            return Err(format!("ls_missing_or_invalid_{field}"));
        }
    };
    if dec < Decimal::ZERO {
        return Err(format!("ls_negative_{field}"));
    }
    Ok(dec)
}

/// Parses a strictly positive decimal from a JSON string or number.
pub(crate) fn parse_positive_decimal(raw: Option<&Value>, field: &str) -> Result<Decimal, String> {
    let dec = parse_non_negative_decimal(raw, field)?;
    if dec <= Decimal::ZERO {
        return Err(format!("ls_non_positive_{field}"));
    }
    Ok(dec)
}

/// Parses an optional positive price (`None`/`null`/`""`/`0`/`"0"` => `Ok(None)`; bool/negative/bad => `Err`).
pub(crate) fn parse_optional_positive_price(
    raw: Option<&Value>,
    currency: &Currency,
    field: &str,
) -> Result<Option<Price>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::Bool(_) | Value::Array(_) | Value::Object(_)) => {
            Err(format!("ls_invalid_price_{field}"))
        }
        Some(other) => {
            let dec = parse_non_negative_decimal(Some(other), field)?;
            if dec.is_zero() {
                return Ok(None);
            }
            decimal_to_price(dec, currency, field).map(Some)
        }
    }
}

/// Parses a non-negative whole integer from a JSON string or number.
pub(crate) fn parse_whole_u64(raw: Option<&Value>, field: &str) -> Result<u64, String> {
    let dec = parse_non_negative_decimal(raw, field)?;
    if !dec.fract().is_zero() {
        return Err(format!("ls_fractional_{field}"));
    }
    u64::try_from(dec).map_err(|_| format!("ls_overflow_{field}"))
}

pub(crate) fn u64_to_qty(value: u64, field: &str) -> Result<Qty, String> {
    Qty::parse(&value.to_string()).map_err(|_| format!("ls_invalid_qty_{field}"))
}

pub(crate) fn decimal_to_price(
    dec: Decimal,
    currency: &Currency,
    field: &str,
) -> Result<Price, String> {
    Price::parse(&dec.normalize().to_string(), currency.clone())
        .map_err(|_| format!("ls_invalid_price_{field}"))
}

pub(crate) fn decimal_to_money(
    dec: Decimal,
    currency: &Currency,
    field: &str,
) -> Result<Money, String> {
    Money::parse(&dec.normalize().to_string(), currency.clone())
        .map_err(|_| format!("ls_invalid_money_{field}"))
}

/// Extracts a required string field from a JSON object (rejects non-strings).
pub(crate) fn required_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Result<&'a str, String> {
    obj.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("ls_missing_str_{key}"))
}

/// Parses an optional non-negative whole integer (`None`/`null`/`""` => `Ok(None)`).
pub(crate) fn parse_optional_whole_u64(
    raw: Option<&Value>,
    field: &str,
) -> Result<Option<u64>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(other) => parse_whole_u64(Some(other), field).map(Some),
    }
}

/// Returns `true` when an LS order status string explicitly marks broker/exchange rejection.
pub(crate) fn is_ls_rejected_label(raw: Option<&Value>) -> bool {
    raw.and_then(Value::as_str)
        .map(str::trim)
        .is_some_and(|s| matches!(s, "거부" | "거절") || s.eq_ignore_ascii_case("rejected"))
}

/// Extracts `(has_explicit_reject_marker, optional_rjt_qty)` from a US `COSAQ00102` row.
pub(crate) fn parse_us_rejection_fields(
    row: &Map<String, Value>,
) -> Result<(bool, Option<u64>), String> {
    let rjt_qty = parse_optional_whole_u64(row.get("RjtQty"), "RjtQty")?;
    let code_rejected = match row.get("OrdTrxPtnCode") {
        Some(Value::String(s)) => matches!(s.trim(), "9" | "09"),
        Some(Value::Number(n)) => n.as_u64() == Some(9),
        None | Some(Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_)) => false,
    };
    let label_rejected = ["OrdTrxPtnNm", "OrdStsNm", "status"]
        .into_iter()
        .any(|k| is_ls_rejected_label(row.get(k)));
    Ok((code_rejected || label_rejected, rjt_qty))
}

pub(crate) fn parse_ls_order_no_u64(raw: &str) -> Option<u64> {
    canonical_ls_order_id(raw).and_then(|c| c.parse::<u64>().ok())
}

pub(crate) fn parse_positive_whole_qty(qty: &Qty, err_code: &str) -> Result<u64, String> {
    let dec = parse_strict_decimal(&qty.value()).ok_or_else(|| err_code.to_owned())?;
    if dec <= Decimal::ZERO || !dec.fract().is_zero() {
        return Err(err_code.to_owned());
    }
    u64::try_from(dec).map_err(|_| err_code.to_owned())
}
