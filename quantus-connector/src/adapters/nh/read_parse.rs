//! Strict NH symbol, leading-zero-preserving order number, date, decimal, and integer parsers.
use qb_types::{Currency, Money, Price, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::nh::json::NhJson,
    core::{parse_strict_decimal, Market},
};

fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

/// Strip the NH prefix only from seven-byte codes. A six-byte symbol can start with A.
pub(crate) fn normalize_kr_symbol(raw: &str) -> Option<String> {
    if has_control(raw) {
        return None;
    }
    let trimmed = raw.trim();
    let code = if trimmed.len() == 7 {
        trimmed.strip_prefix('A')?
    } else {
        trimmed
    };
    (code.len() == 6 && code.bytes().all(|b| b.is_ascii_alphanumeric())).then(|| code.to_owned())
}

/// Validates a caller-supplied KR stock symbol (no surrounding whitespace).
pub(crate) fn normalize_kr_input_symbol(raw: &str) -> Option<String> {
    if has_control(raw) || raw.trim() != raw {
        return None;
    }
    // Order and reconciliation inputs retain their numeric-only contract.
    normalize_kr_symbol(raw).filter(|code| code.bytes().all(|b| b.is_ascii_digit()))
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

/// Validates a strictly positive NH order number (`1..=max_digits` ASCII digits, numeric value `> 0`),
/// preserving the exact trimmed digit string (including leading zeros such as `"0008901"`).
pub(crate) fn parse_order_number_str_preserving_zeros(
    raw: &str,
    max_digits: usize,
) -> Option<(String, u64)> {
    if has_control(raw) {
        return None;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > max_digits
        || !trimmed.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let numeric = trimmed.parse::<u64>().ok().filter(|&n| n > 0)?;
    Some((trimmed.to_owned(), numeric))
}

/// Extracts a positive NH order number from a JSON string or unsigned integer, preserving leading zeros.
pub(crate) fn parse_order_number_preserving_zeros(
    raw: Option<&NhJson>,
    max_digits: usize,
) -> Option<(String, u64)> {
    match raw {
        Some(NhJson::String(s)) => parse_order_number_str_preserving_zeros(s, max_digits),
        Some(NhJson::Number(token)) if token.bytes().all(|b| b.is_ascii_digit()) => {
            let n = token.parse::<u64>().ok().filter(|&v| v > 0)?;
            let text = n.to_string();
            (text.len() <= max_digits).then_some((text, n))
        }
        Some(
            NhJson::Number(_)
            | NhJson::Null
            | NhJson::Bool(_)
            | NhJson::Array(_)
            | NhJson::Object(_),
        )
        | None => None,
    }
}

/// Parses an optional parent/original order number (`None`/null/empty/`0`/`"0"` => `Ok(None)`).
pub(crate) fn parse_optional_parent_order_no(
    raw: Option<&NhJson>,
    max_digits: usize,
) -> Result<Option<(String, u64)>, String> {
    match raw {
        None | Some(NhJson::Null) => Ok(None),
        Some(NhJson::Number(token)) if token.bytes().all(|b| b.is_ascii_digit()) => {
            match token.parse::<u64>().ok() {
                Some(0) => Ok(None),
                Some(n) => {
                    let text = n.to_string();
                    if text.len() > max_digits {
                        Err("nh_invalid_parent_order_no".to_owned())
                    } else {
                        Ok(Some((text, n)))
                    }
                }
                None => Err("nh_invalid_parent_order_no".to_owned()),
            }
        }
        Some(NhJson::String(s)) if has_control(s) => Err("nh_invalid_parent_order_no".to_owned()),
        Some(NhJson::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed.bytes().all(|b| b == b'0') {
                return Ok(None);
            }
            parse_order_number_str_preserving_zeros(trimmed, max_digits)
                .map(Some)
                .ok_or_else(|| "nh_invalid_parent_order_no".to_owned())
        }
        Some(NhJson::Number(_) | NhJson::Bool(_) | NhJson::Array(_) | NhJson::Object(_)) => {
            Err("nh_invalid_parent_order_no".to_owned())
        }
    }
}

pub(crate) fn currency_for_market(market: Market) -> Result<Currency, String> {
    match market {
        Market::Kr => Currency::new("KRW").map_err(|_| "invalid_krw".to_owned()),
        Market::Us => Currency::new("USD").map_err(|_| "invalid_usd".to_owned()),
        Market::Crypto => Err("unsupported_market".to_owned()),
    }
}

/// Parses a strict `Decimal` from a fixed-point or scientific-notation token without float rounding.
fn parse_nh_decimal(text: &str) -> Option<Decimal> {
    if !text.is_ascii() || has_control(text) {
        return None;
    }
    let Some((mantissa, exponent)) = text.split_once(['e', 'E']) else {
        return parse_strict_decimal(text);
    };
    let mut parts = mantissa.strip_prefix('-').unwrap_or(mantissa).split('.');
    let whole = parts.next()?;
    let frac = parts.next();
    let exp_digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
    let valid_mantissa = !whole.is_empty()
        && whole.bytes().all(|b| b.is_ascii_digit())
        && !frac.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()))
        && parts.next().is_none();
    if !valid_mantissa || exp_digits.is_empty() || !exp_digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Decimal::from_scientific(text).ok()
}

/// Parses a strict non-negative `Decimal` directly from a lossless JSON string or raw numeric token.
pub(crate) fn parse_non_negative_decimal(
    raw: Option<&NhJson>,
    field: &str,
) -> Result<Decimal, String> {
    let dec = match raw {
        Some(NhJson::String(text)) => {
            if has_control(text) {
                return Err(format!("nh_invalid_decimal_{field}"));
            }
            parse_nh_decimal(text.trim()).ok_or_else(|| format!("nh_invalid_decimal_{field}"))?
        }
        Some(NhJson::Number(token)) => {
            parse_nh_decimal(token).ok_or_else(|| format!("nh_invalid_number_{field}"))?
        }
        Some(NhJson::Null | NhJson::Bool(_) | NhJson::Array(_) | NhJson::Object(_)) | None => {
            return Err(format!("nh_missing_or_invalid_{field}"));
        }
    };
    if dec < Decimal::ZERO {
        return Err(format!("nh_negative_{field}"));
    }
    Ok(dec)
}

/// Parses a strictly positive `Decimal` (`> 0`).
pub(crate) fn parse_positive_decimal(raw: Option<&NhJson>, field: &str) -> Result<Decimal, String> {
    let dec = parse_non_negative_decimal(raw, field)?;
    if dec <= Decimal::ZERO {
        return Err(format!("nh_non_positive_{field}"));
    }
    Ok(dec)
}

/// Parses an optional positive price (`None`/null/`""`/whitespace/`0`/`"0"` => `Ok(None)`).
pub(crate) fn parse_optional_positive_decimal(
    raw: Option<&NhJson>,
    field: &str,
) -> Result<Option<Decimal>, String> {
    match raw {
        None | Some(NhJson::Null) => Ok(None),
        Some(NhJson::String(s)) if has_control(s) => Err(format!("nh_invalid_decimal_{field}")),
        Some(NhJson::String(s)) if s.trim().is_empty() => Ok(None),
        Some(val) => {
            let dec = parse_non_negative_decimal(Some(val), field)?;
            Ok((dec > Decimal::ZERO).then_some(dec))
        }
    }
}

/// Parses a non-negative whole integer from a JSON string or raw numeric token.
pub(crate) fn parse_whole_u64(raw: Option<&NhJson>, field: &str) -> Result<u64, String> {
    let dec = parse_non_negative_decimal(raw, field)?;
    if !dec.fract().is_zero() {
        return Err(format!("nh_fractional_{field}"));
    }
    u64::try_from(dec).map_err(|_| format!("nh_overflow_{field}"))
}

/// Parses an optional whole integer (`None`/null/`""`/whitespace => `Ok(0)`).
pub(crate) fn parse_optional_whole_u64(raw: Option<&NhJson>, field: &str) -> Result<u64, String> {
    match raw {
        None | Some(NhJson::Null) => Ok(0),
        Some(NhJson::String(s)) if has_control(s) => Err(format!("nh_invalid_decimal_{field}")),
        Some(NhJson::String(s)) if s.trim().is_empty() => Ok(0),
        Some(val) => parse_whole_u64(Some(val), field),
    }
}

pub(crate) fn u64_to_qty(value: u64, field: &str) -> Result<Qty, String> {
    Qty::parse(&value.to_string()).map_err(|_| format!("nh_invalid_qty_{field}"))
}

pub(crate) fn decimal_to_price(
    dec: Decimal,
    currency: &Currency,
    field: &str,
) -> Result<Price, String> {
    Price::parse(&dec.normalize().to_string(), currency.clone())
        .map_err(|_| format!("nh_invalid_price_{field}"))
}

pub(crate) fn decimal_to_money(
    dec: Decimal,
    currency: &Currency,
    field: &str,
) -> Result<Money, String> {
    Money::parse(&dec.normalize().to_string(), currency.clone())
        .map_err(|_| format!("nh_invalid_money_{field}"))
}

pub(crate) fn optional_non_empty_str(val: Option<&NhJson>) -> Result<Option<&str>, String> {
    match val {
        None | Some(NhJson::Null) => Ok(None),
        Some(NhJson::String(s)) if has_control(s) => Err("nh_malformed_string_field".to_owned()),
        Some(NhJson::String(s)) => {
            let t = s.trim();
            Ok((!t.is_empty()).then_some(t))
        }
        Some(_) => Err("nh_malformed_string_field".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        optional_non_empty_str, parse_nh_decimal, parse_non_negative_decimal,
        parse_optional_parent_order_no, parse_optional_positive_decimal, parse_optional_whole_u64,
        parse_positive_decimal, parse_whole_u64,
    };
    use crate::adapters::nh::json::NhJson;

    #[test]
    fn kr_symbols_preserve_six_alphanumeric_characters() {
        assert!(super::normalize_kr_input_symbol("00088K").is_none());
        assert_eq!(
            super::normalize_kr_input_symbol("A005930").as_deref(),
            Some("005930")
        );
        for code in ["005930", "00088K", "A12345", "012abC"] {
            assert_eq!(super::normalize_kr_symbol(code).as_deref(), Some(code));
            assert_eq!(
                super::normalize_kr_symbol(&format!(" A{code} ")).as_deref(),
                Some(code)
            );
        }
        for bad in [
            "12345", "B123456", "A1234567", "0059-0", "00한A", "005930\n",
        ] {
            assert!(super::normalize_kr_symbol(bad).is_none());
        }
    }

    #[test]
    fn scientific_decimal_parses_losslessly_and_rejects_invalid() {
        let fmt_ok = |j: NhJson| {
            parse_non_negative_decimal(Some(&j), "x")
                .ok()
                .map(|d| d.normalize().to_string())
        };
        for (raw, want) in [
            ("1.2e2", "120"),
            ("1E5", "100000"),
            ("5e-2", "0.05"),
            ("1.2e+2", "120"),
            ("0e0", "0"),
        ] {
            assert_eq!(
                fmt_ok(NhJson::Number(raw.to_owned())).as_deref(),
                Some(want)
            );
            assert_eq!(
                fmt_ok(NhJson::String(raw.to_owned())).as_deref(),
                Some(want)
            );
        }
        for bad in [
            "NaN",
            "Inf",
            "infinity",
            "1e99999",
            "1e-99999",
            "1e-29",
            "1e",
            "1.e2",
            ".5e2",
            "+1e2",
            "1e+",
            "1.2e2e3",
            "1.2 e2",
            "1.2e2\n",
            "1.2e2\0",
            "\u{0085}1.2e2",
        ] {
            assert!(parse_nh_decimal(bad).is_none());
            assert!(
                parse_non_negative_decimal(Some(&NhJson::String(bad.to_owned())), "x").is_err()
            );
        }
        assert!(parse_nh_decimal("\u{00A0}1.2e2").is_none());
        assert_eq!(
            fmt_ok(NhJson::String("\u{00A0}1.2e2".to_owned())).as_deref(),
            Some("120")
        );
        assert_eq!(
            optional_non_empty_str(Some(&NhJson::String("\u{00A0}2".to_owned()))),
            Ok(Some("2"))
        );
        assert!(parse_non_negative_decimal(Some(&NhJson::String("-1e2".to_owned())), "x").is_err());
        for ctrl in ["\u{0085}1.2e2", "\n", "\t", "\u{0085}"] {
            let v = NhJson::String(ctrl.to_owned());
            assert!(parse_nh_decimal(ctrl).is_none());
            assert!(parse_non_negative_decimal(Some(&v), "x").is_err());
            assert!(parse_positive_decimal(Some(&v), "x").is_err());
            assert!(parse_optional_positive_decimal(Some(&v), "x").is_err());
            assert!(parse_whole_u64(Some(&v), "x").is_err());
            assert!(parse_optional_whole_u64(Some(&v), "x").is_err());
            assert!(parse_optional_parent_order_no(Some(&v), 11).is_err());
            assert!(optional_non_empty_str(Some(&v)).is_err());
        }
        for blank in ["", "   ", "\u{00A0}"] {
            let v = NhJson::String(blank.to_owned());
            assert_eq!(parse_optional_positive_decimal(Some(&v), "x"), Ok(None));
            assert_eq!(parse_optional_whole_u64(Some(&v), "x"), Ok(0));
            assert_eq!(optional_non_empty_str(Some(&v)), Ok(None));
        }
    }
}
