//! Strict DBFI symbol, date, order-number, decimal, and integer primitive parsers.
use qb_types::{time::UtcInstant, Currency, Money, Price, Qty};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::core::{parse_strict_decimal, Market};

/// Normalizes a KR stock code (optional leading `'A'` + exactly 6 ASCII digits).
pub(crate) fn normalize_kr_symbol(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let code = trimmed.strip_prefix('A').unwrap_or(trimmed);
    if code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()) {
        Some(code.to_owned())
    } else {
        None
    }
}

/// Validates a caller-supplied KR stock symbol (no surrounding whitespace, optional `'A'` + 6 digits).
pub(crate) fn normalize_kr_input_symbol(raw: &str) -> Option<String> {
    if raw.trim() != raw {
        return None;
    }
    normalize_kr_symbol(raw)
}

/// Validates a US equity symbol (`1..=12` uppercase ASCII letters/digits/`.`/`-`).
pub(crate) fn is_valid_us_symbol(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 12
        && raw
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
}

pub(crate) fn normalize_input_symbol(market: Market, raw: &str) -> Option<String> {
    match market {
        Market::Kr => normalize_kr_input_symbol(raw),
        Market::Us => is_valid_us_symbol(raw).then(|| raw.to_owned()),
        Market::Crypto => None,
    }
}

/// Canonicalizes a strictly positive numeric DBFI order number (`u64 > 0`).
pub(crate) fn parse_positive_order_no_str(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 20 || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<u64>().ok().filter(|&n| n > 0)
}

pub(crate) fn parse_positive_order_no_val(raw: Option<&Value>) -> Option<u64> {
    match raw {
        Some(Value::Number(num)) => num.as_u64().filter(|&n| n > 0),
        Some(Value::String(s)) => parse_positive_order_no_str(s),
        Some(Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_)) | None => None,
    }
}

/// Parses optional parent order number (`0` / empty / null => `Ok(None)`).
pub(crate) fn parse_optional_parent_order_no(raw: Option<&Value>) -> Result<Option<u64>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(num)) => match num.as_u64() {
            Some(0) => Ok(None),
            Some(n) => Ok(Some(n)),
            None => Err("dbfi_invalid_org_ord_no".to_owned()),
        },
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return Err("dbfi_invalid_org_ord_no".to_owned());
            }
            let val = trimmed
                .parse::<u64>()
                .map_err(|_| "dbfi_invalid_org_ord_no".to_owned())?;
            Ok((val > 0).then_some(val))
        }
        Some(Value::Bool(_) | Value::Array(_) | Value::Object(_)) => {
            Err("dbfi_invalid_org_ord_no".to_owned())
        }
    }
}

/// Validates a `YYYYMMDD` date string.
pub(crate) fn is_valid_yyyymmdd(raw: &str) -> bool {
    if raw.len() != 8 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let year_ok = raw
        .get(0..4)
        .and_then(|s| s.parse::<u32>().ok())
        .is_some_and(|y| (2000..=2100).contains(&y));
    let month_ok = raw
        .get(4..6)
        .and_then(|s| s.parse::<u32>().ok())
        .is_some_and(|m| (1..=12).contains(&m));
    let day_ok = raw
        .get(6..8)
        .and_then(|s| s.parse::<u32>().ok())
        .is_some_and(|d| (1..=31).contains(&d));
    year_ok && month_ok && day_ok
}

pub(crate) fn utc_yyyymmdd(now: UtcInstant) -> String {
    let dt = now.utc();
    let month = u8::from(dt.month());
    format!("{:04}{:02}{:02}", dt.year(), month, dt.day())
}

pub(crate) fn currency_for_market(market: Market) -> Result<Currency, String> {
    match market {
        Market::Kr => Currency::new("KRW").map_err(|_| "invalid_krw".to_owned()),
        Market::Us => Currency::new("USD").map_err(|_| "invalid_usd".to_owned()),
        Market::Crypto => Err("unsupported_market".to_owned()),
    }
}

/// Parses a strict non-negative decimal from JSON string or unsigned integer (rejects negative/null).
pub(crate) fn parse_non_negative_decimal(
    raw: Option<&Value>,
    field: &str,
) -> Result<Decimal, String> {
    let dec = match raw {
        Some(Value::String(text)) => parse_strict_decimal(text.trim())
            .ok_or_else(|| format!("dbfi_invalid_decimal_{field}"))?,
        Some(Value::Number(num)) => {
            let u = num
                .as_u64()
                .ok_or_else(|| format!("dbfi_invalid_number_{field}"))?;
            Decimal::from(u)
        }
        Some(Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_)) | None => {
            return Err(format!("dbfi_missing_or_invalid_{field}"));
        }
    };
    if dec < Decimal::ZERO {
        return Err(format!("dbfi_negative_{field}"));
    }
    Ok(dec)
}

/// Parses a non-negative whole integer from JSON string or unsigned integer.
pub(crate) fn parse_whole_u64(raw: Option<&Value>, field: &str) -> Result<u64, String> {
    let dec = parse_non_negative_decimal(raw, field)?;
    if !dec.fract().is_zero() {
        return Err(format!("dbfi_fractional_{field}"));
    }
    u64::try_from(dec).map_err(|_| format!("dbfi_overflow_{field}"))
}

pub(crate) fn parse_positive_whole_qty(qty: &Qty, err_code: &str) -> Result<u64, String> {
    let dec = parse_strict_decimal(&qty.value()).ok_or_else(|| err_code.to_owned())?;
    if dec <= Decimal::ZERO || !dec.fract().is_zero() {
        return Err(err_code.to_owned());
    }
    u64::try_from(dec).map_err(|_| err_code.to_owned())
}

pub(crate) fn u64_to_qty(value: u64, field: &str) -> Result<Qty, String> {
    Qty::parse(&value.to_string()).map_err(|_| format!("dbfi_invalid_qty_{field}"))
}

pub(crate) fn decimal_to_price(
    dec: Decimal,
    currency: &Currency,
    field: &str,
) -> Result<Price, String> {
    Price::parse(&dec.normalize().to_string(), currency.clone())
        .map_err(|_| format!("dbfi_invalid_price_{field}"))
}

pub(crate) fn decimal_to_money(
    dec: Decimal,
    currency: &Currency,
    field: &str,
) -> Result<Money, String> {
    Money::parse(&dec.normalize().to_string(), currency.clone())
        .map_err(|_| format!("dbfi_invalid_money_{field}"))
}

pub(crate) fn is_non_empty_value(val: &Value) -> bool {
    !val.is_null() && val.as_str().is_none_or(|s| !s.trim().is_empty())
}

pub(crate) fn first_non_empty<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|key| obj.get(*key).filter(|val| is_non_empty_value(val)))
}

pub(crate) const KR_OUT_AVAIL_KEYS: &[&str] =
    &["MgnRat100pctOrdAbleAmt", "OrdAbleAmt", "MnyOrdAbleAmt"];
pub(crate) const KR_BAL_AVAIL_KEYS: &[&str] = &["OrdAbleAmt", "MnyOrdAbleAmt"];
pub(crate) const KR_OUT1_CONSERVATIVE_CASH_KEYS: &[&str] = &[
    "PrsmptMnyoutAbleAmtD2",
    "WthdwAbleAmt",
    "PrsmptMnyoutAbleAmtD1",
    "DpsBalAmt",
];
pub(crate) const KR_OUT1_TOTAL_KEYS: &[&str] = &["DpsBalAmt", "PrsmptDpsD2", "PrsmptDpsD1"];
pub(crate) const KR_OUT1_ALL_CASH_KEYS: &[&str] = &[
    "MgnRat100pctOrdAbleAmt",
    "OrdAbleAmt",
    "MnyOrdAbleAmt",
    "PrsmptMnyoutAbleAmtD2",
    "WthdwAbleAmt",
    "PrsmptMnyoutAbleAmtD1",
    "DpsBalAmt",
    "PrsmptDpsD2",
    "PrsmptDpsD1",
];

/// Parses every present non-empty key in `keys` as a strict non-negative decimal and returns
/// their conservative minimum (`Ok(None)` when absent; fails closed on any invalid or negative value).
pub(crate) fn min_non_negative_decimal(
    obj: &Map<String, Value>,
    keys: &[&str],
) -> Result<Option<Decimal>, String> {
    let mut min_val: Option<Decimal> = None;
    for key in keys {
        if let Some(val) = obj.get(*key).filter(|v| is_non_empty_value(v)) {
            let dec = parse_non_negative_decimal(Some(val), key)?;
            min_val = Some(min_val.map_or(dec, |cur| cur.min(dec)));
        }
    }
    Ok(min_val)
}

/// Validates optional `Out1` on KR `acnt-deposit` before branch selection: absent => `Ok(None)`,
/// non-object (including `null`) => `Err(...)`, object => strictly validates every present
/// cash/settlement key without skipping `null` or blank strings.
pub(crate) fn validate_kr_deposit_out1(
    deposit_obj: &Map<String, Value>,
) -> Result<Option<&Map<String, Value>>, String> {
    let Some(raw) = deposit_obj.get("Out1") else {
        return Ok(None);
    };
    let obj = raw
        .as_object()
        .ok_or_else(|| "dbfi_kr_deposit_out1_not_object".to_owned())?;
    for key in KR_OUT1_ALL_CASH_KEYS {
        if let Some(val) = obj.get(*key) {
            parse_non_negative_decimal(Some(val), key)?;
        }
    }
    Ok(Some(obj))
}

/// Resolves KR available cash in strict priority:
/// `dep_out` -> `last_bal` -> `dep_out1` explicit orderable -> `dep_out1` conservative minimum.
pub(crate) fn resolve_kr_available_cash(
    dep_out: &Map<String, Value>,
    last_bal: &Map<String, Value>,
    dep_out1: Option<&Map<String, Value>>,
) -> Result<Decimal, String> {
    if let Some(raw_avail) = first_non_empty(dep_out, KR_OUT_AVAIL_KEYS)
        .or_else(|| first_non_empty(last_bal, KR_BAL_AVAIL_KEYS))
        .or_else(|| dep_out1.and_then(|o1| first_non_empty(o1, KR_OUT_AVAIL_KEYS)))
    {
        return parse_non_negative_decimal(Some(raw_avail), "available_cash");
    }
    dep_out1
        .map(|o1| min_non_negative_decimal(o1, KR_OUT1_CONSERVATIVE_CASH_KEYS))
        .transpose()?
        .flatten()
        .ok_or_else(|| "dbfi_kr_missing_available_cash".to_owned())
}

pub(crate) fn parse_optional_qty(raw: Option<&Value>, field: &str) -> Result<Option<Qty>, String> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_null() || val.as_str().is_some_and(|s| s.trim().is_empty()) {
        return Ok(None);
    }
    let u = parse_whole_u64(Some(val), field)?;
    u64_to_qty(u, field).map(Some)
}
