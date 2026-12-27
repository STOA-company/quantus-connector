//! Strict Kiwoom symbol, order-number, signed-price, cash, and whole-quantity parsers (zero floats).
use qb_types::{Currency, Money, Price, Qty};
use rust_decimal::Decimal;
use serde_json::Value;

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

/// Validates a US equity symbol (1..=12 uppercase ASCII letters/digits/`.`/`-`).
pub(crate) fn is_valid_us_symbol(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= 12
        && raw
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-'))
}

/// Normalizes a market symbol from caller input.
pub(crate) fn normalize_input_symbol(market: Market, raw: &str) -> Option<String> {
    match market {
        Market::Kr => normalize_kr_input_symbol(raw),
        Market::Us => is_valid_us_symbol(raw).then(|| raw.to_owned()),
        Market::Crypto => None,
    }
}

/// Validates a KR order number: `[0-9]{1,7}` and integer value > 0 (`"0000000"` rejected).
pub(crate) fn is_valid_kr_order_no(raw: &str) -> bool {
    (1..=7).contains(&raw.len())
        && raw.bytes().all(|b| b.is_ascii_digit())
        && raw.parse::<u64>().is_ok_and(|n| n > 0)
}

/// Validates a US order number: `[0-9]{1,9}` and integer value > 0 (`"000000000"` rejected).
pub(crate) fn is_valid_us_order_no(raw: &str) -> bool {
    (1..=9).contains(&raw.len())
        && raw.bytes().all(|b| b.is_ascii_digit())
        && raw.parse::<u64>().is_ok_and(|n| n > 0)
}

/// Validates an order number for the given market (`Kr` or `Us`).
pub(crate) fn is_valid_market_order_no(market: Market, raw: &str) -> bool {
    match market {
        Market::Kr => is_valid_kr_order_no(raw),
        Market::Us => is_valid_us_order_no(raw),
        Market::Crypto => false,
    }
}

/// Parses an unsigned strict decimal string (rejects leading `+` or `-` so double signs fail).
fn parse_unsigned_strict_decimal(unsigned: &str) -> Option<Decimal> {
    if unsigned.is_empty() || unsigned.starts_with('-') || unsigned.starts_with('+') {
        return None;
    }
    parse_strict_decimal(unsigned)
}

/// Parses a Kiwoom direction-signed price string (e.g. `"+74100"`, `"-85200"`, `" -85200"`, `"+201.4700"`),
/// stripping at most one leading sign and returning its exact non-negative `Decimal` magnitude.
pub(crate) fn parse_signed_magnitude_decimal(
    raw: Option<&Value>,
    field: &str,
) -> Result<Decimal, String> {
    let text = raw
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("kiwoom_missing_or_invalid_{field}"))?;
    let unsigned = text
        .strip_prefix('+')
        .or_else(|| text.strip_prefix('-'))
        .unwrap_or(text);
    parse_unsigned_strict_decimal(unsigned).ok_or_else(|| format!("kiwoom_invalid_price_{field}"))
}

/// Parses a strictly positive Kiwoom price (`> 0`) into exact `Price`.
pub(crate) fn parse_positive_signed_price(
    raw: Option<&Value>,
    currency: &Currency,
    field: &str,
) -> Result<Price, String> {
    let dec = parse_signed_magnitude_decimal(raw, field)?;
    if dec <= Decimal::ZERO {
        return Err(format!("kiwoom_non_positive_price_{field}"));
    }
    decimal_to_price(dec, currency, field)
}

/// Parses a non-negative Kiwoom price (`>= 0`) into exact `Price` (for holdings average/last).
pub(crate) fn parse_non_negative_signed_price(
    raw: Option<&Value>,
    currency: &Currency,
    field: &str,
) -> Result<Price, String> {
    let dec = parse_signed_magnitude_decimal(raw, field)?;
    decimal_to_price(dec, currency, field)
}

/// Parses an optional Kiwoom price: missing, `null`, empty, or zero => `Ok(None)`.
pub(crate) fn parse_optional_signed_price(
    raw: Option<&Value>,
    currency: &Currency,
    field: &str,
) -> Result<Option<Price>, String> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let text = val
        .as_str()
        .map(str::trim)
        .ok_or_else(|| format!("kiwoom_non_string_{field}"))?;
    if text.is_empty() {
        return Ok(None);
    }
    let dec = parse_signed_magnitude_decimal(Some(val), field)?;
    if dec.is_zero() {
        return Ok(None);
    }
    decimal_to_price(dec, currency, field).map(Some)
}

/// Parses a KR `kt00001` cash field: signed decimal string where negative values clamp to `0`.
/// Rejects missing, `null`, `bool`, non-string, empty, or non-decimal values as `Err`.
pub(crate) fn parse_kr_cash_clamped(raw: Option<&Value>, field: &str) -> Result<Decimal, String> {
    let text = raw
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("kiwoom_invalid_cash_{field}"))?;
    let (negative, unsigned) = if let Some(rest) = text.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = text.strip_prefix('+') {
        (false, rest)
    } else {
        (false, text)
    };
    let mag = parse_unsigned_strict_decimal(unsigned)
        .ok_or_else(|| format!("kiwoom_invalid_cash_{field}"))?;
    if negative {
        Ok(Decimal::ZERO)
    } else {
        Ok(mag)
    }
}

/// Parses a strict non-negative decimal string (used for US cash and market values).
pub(crate) fn parse_non_negative_decimal_str(
    raw: Option<&Value>,
    field: &str,
) -> Result<Decimal, String> {
    let text = raw
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("kiwoom_missing_or_invalid_{field}"))?;
    let dec = parse_unsigned_strict_decimal(text)
        .ok_or_else(|| format!("kiwoom_invalid_decimal_{field}"))?;
    if dec < Decimal::ZERO {
        return Err(format!("kiwoom_negative_{field}"));
    }
    Ok(dec)
}

/// Parses a non-negative whole integer string (allowing leading zeros) into `u64`.
pub(crate) fn parse_whole_u64_field(raw: Option<&Value>, field: &str) -> Result<u64, String> {
    let text = raw
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("kiwoom_missing_or_invalid_{field}"))?;
    let dec = parse_unsigned_strict_decimal(text)
        .ok_or_else(|| format!("kiwoom_invalid_whole_{field}"))?;
    if !dec.fract().is_zero() {
        return Err(format!("kiwoom_fractional_{field}"));
    }
    u64::try_from(dec).map_err(|_| format!("kiwoom_overflow_{field}"))
}

/// Domestic kt00007, kt00018 and kt10003 can return signed, zero-padded counts
/// and whole won. Unlike direction-signed quote prices, negatives are invalid.
pub(crate) fn parse_kr_whole_field(raw: Option<&Value>, field: &str) -> Result<u64, String> {
    let Some(digits) = raw
        .and_then(Value::as_str)
        .and_then(|s| s.trim().strip_prefix('+'))
    else {
        return parse_whole_u64_field(raw, field);
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("kiwoom_invalid_whole_{field}"));
    }
    digits
        .parse()
        .map_err(|_| format!("kiwoom_overflow_{field}"))
}

/// Parses a `Qty` as a strictly positive whole integer `u64`.
pub(crate) fn parse_positive_whole_qty(qty: &Qty, err_code: &str) -> Result<u64, String> {
    let text = qty.value();
    let dec = parse_strict_decimal(&text).ok_or_else(|| err_code.to_owned())?;
    if dec <= Decimal::ZERO || !dec.fract().is_zero() {
        return Err(err_code.to_owned());
    }
    u64::try_from(dec).map_err(|_| err_code.to_owned())
}

pub(crate) fn required_str<'a>(raw: Option<&'a Value>, field: &str) -> Result<&'a str, String> {
    raw.and_then(Value::as_str)
        .ok_or_else(|| format!("kiwoom_missing_or_non_string_{field}"))
}

pub(crate) fn u64_to_qty(value: u64, field: &str) -> Result<Qty, String> {
    Qty::parse(&value.to_string()).map_err(|_| format!("kiwoom_invalid_qty_{field}"))
}

pub(crate) fn decimal_to_price(
    dec: Decimal,
    currency: &Currency,
    field: &str,
) -> Result<Price, String> {
    Price::parse(&dec.normalize().to_string(), currency.clone())
        .map_err(|_| format!("kiwoom_invalid_price_{field}"))
}

pub(crate) fn decimal_to_money(
    dec: Decimal,
    currency: &Currency,
    field: &str,
) -> Result<Money, String> {
    Money::parse(&dec.normalize().to_string(), currency.clone())
        .map_err(|_| format!("kiwoom_invalid_money_{field}"))
}

pub(crate) fn currency_for_market(market: Market) -> Result<Currency, String> {
    match market {
        Market::Kr => Currency::new("KRW").map_err(|_| "invalid_krw".to_owned()),
        Market::Us => Currency::new("USD").map_err(|_| "invalid_usd".to_owned()),
        Market::Crypto => Err("unsupported_market".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_kr_whole_field, parse_whole_u64_field, Value};

    #[test]
    fn kr_signed_counts_never_turn_negatives_or_malformed_values_into_shares() {
        for raw in [
            "-1",
            "++2",
            "+-2",
            "+",
            "+1.5",
            "+1e1",
            "+18446744073709551616",
        ] {
            assert!(parse_kr_whole_field(Some(&Value::from(raw)), "ord_qty").is_err());
        }
        let positive = Value::from("+000000002");
        assert_eq!(parse_kr_whole_field(Some(&positive), "ord_qty"), Ok(2));
        assert!(parse_whole_u64_field(Some(&positive), "ord_qty").is_err());
    }
}
