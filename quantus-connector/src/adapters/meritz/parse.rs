//! Strict Meritz symbol, order-number, venue-suffix, decimal, and query-encoding parsers.
use qb_types::{Currency, Money, Price, Qty};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::meritz::env::{MeritzUsVenue, RowUsVenue},
    core::{parse_strict_decimal, Market},
};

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

/// Parses a Meritz positive order number (`[0-9]{1,12}`, integer value > 0; rejects `0`/bool).
pub(crate) fn parse_meritz_order_no_str(raw: &str) -> Option<(u64, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 12 || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let num = trimmed.parse::<u64>().ok().filter(|&n| n > 0)?;
    Some((num, num.to_string()))
}

pub(crate) fn parse_meritz_order_no_val(raw: Option<&Value>) -> Option<(u64, String)> {
    match raw {
        Some(Value::Number(num)) => {
            let n = num.as_u64().filter(|&v| v > 0)?;
            let text = n.to_string();
            (text.len() <= 12).then_some((n, text))
        }
        Some(Value::String(text)) => parse_meritz_order_no_str(text),
        Some(Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_)) | None => None,
    }
}

/// Extracts `(symbol, RowUsVenue)` from a US order history row.
pub(crate) fn extract_us_history_symbol_and_venue(
    row: &Map<String, Value>,
) -> Result<(String, RowUsVenue), String> {
    let raw_iscd = row
        .get("iscd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "meritz_us_history_missing_iscd".to_owned())?;

    let (symbol, suffix_venue) = split_us_iscd(raw_iscd)?;
    let explicit_vendor = parse_opt_venue_field(
        row.get("ovrs_exch_vndr_idno"),
        MeritzUsVenue::parse_order_vendor_code,
    );
    let explicit_mrkt =
        parse_opt_venue_field(row.get("mrkt_cls_code"), MeritzUsVenue::parse_quote_code);
    let venue = merge_row_venues(
        merge_row_venues(suffix_venue, explicit_vendor),
        explicit_mrkt,
    );
    Ok((symbol, venue))
}

fn split_us_iscd(raw: &str) -> Result<(String, RowUsVenue), String> {
    if let Some((head, tail)) = raw.rsplit_once('.') {
        if let Some(v) = MeritzUsVenue::parse_quote_code(tail) {
            if is_valid_us_symbol(head) {
                return Ok((head.to_owned(), RowUsVenue::Known(v)));
            }
            return Err("meritz_us_history_invalid_symbol".to_owned());
        }
        if tail.len() == 1 && is_valid_us_symbol(raw) {
            return Ok((raw.to_owned(), RowUsVenue::Unspecified));
        }
        if is_valid_us_symbol(head) {
            return Ok((head.to_owned(), RowUsVenue::InvalidOrConflicting));
        }
        return Err("meritz_us_history_invalid_symbol".to_owned());
    }
    if is_valid_us_symbol(raw) {
        Ok((raw.to_owned(), RowUsVenue::Unspecified))
    } else {
        Err("meritz_us_history_invalid_symbol".to_owned())
    }
}

fn parse_opt_venue_field(
    raw: Option<&Value>,
    parser: fn(&str) -> Option<MeritzUsVenue>,
) -> RowUsVenue {
    match raw {
        None | Some(Value::Null) => RowUsVenue::Unspecified,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                RowUsVenue::Unspecified
            } else {
                parser(trimmed).map_or(RowUsVenue::InvalidOrConflicting, RowUsVenue::Known)
            }
        }
        Some(Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
            RowUsVenue::InvalidOrConflicting
        }
    }
}

fn merge_row_venues(left: RowUsVenue, right: RowUsVenue) -> RowUsVenue {
    match (left, right) {
        (RowUsVenue::InvalidOrConflicting, _) | (_, RowUsVenue::InvalidOrConflicting) => {
            RowUsVenue::InvalidOrConflicting
        }
        (RowUsVenue::Known(a), RowUsVenue::Known(b)) if a == b => RowUsVenue::Known(a),
        (RowUsVenue::Known(_), RowUsVenue::Known(_)) => RowUsVenue::InvalidOrConflicting,
        (RowUsVenue::Known(v), RowUsVenue::Unspecified)
        | (RowUsVenue::Unspecified, RowUsVenue::Known(v)) => RowUsVenue::Known(v),
        (RowUsVenue::Unspecified, RowUsVenue::Unspecified) => RowUsVenue::Unspecified,
    }
}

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

pub(crate) fn currency_for_market(market: Market) -> Result<Currency, String> {
    match market {
        Market::Kr => Currency::new("KRW").map_err(|_| "invalid_krw".to_owned()),
        Market::Us => Currency::new("USD").map_err(|_| "invalid_usd".to_owned()),
        Market::Crypto => Err("unsupported_market".to_owned()),
    }
}

/// Parses a strict non-negative decimal from a JSON string or unsigned integer (rejects bool/null/neg).
pub(crate) fn parse_non_negative_decimal(
    raw: Option<&Value>,
    field: &str,
) -> Result<Decimal, String> {
    let dec = match raw {
        Some(Value::String(text)) => parse_strict_decimal(text.trim())
            .ok_or_else(|| format!("meritz_invalid_decimal_{field}"))?,
        Some(Value::Number(num)) => {
            let u = num
                .as_u64()
                .ok_or_else(|| format!("meritz_invalid_number_{field}"))?;
            Decimal::from(u)
        }
        Some(Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_)) | None => {
            return Err(format!("meritz_missing_or_invalid_{field}"));
        }
    };
    if dec < Decimal::ZERO {
        return Err(format!("meritz_negative_{field}"));
    }
    Ok(dec)
}

/// Parses an optional positive price (`None`, `null`, `""`, or `0` => `Ok(None)`).
pub(crate) fn parse_optional_positive_price(
    raw: Option<&Value>,
    currency: &Currency,
    field: &str,
) -> Result<Option<Price>, String> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_null() || val.as_str().is_some_and(|s| s.trim().is_empty()) {
        return Ok(None);
    }
    let dec = parse_non_negative_decimal(Some(val), field)?;
    if dec.is_zero() {
        return Ok(None);
    }
    decimal_to_price(dec, currency, field).map(Some)
}

pub(crate) fn parse_whole_u64(raw: Option<&Value>, field: &str) -> Result<u64, String> {
    let dec = parse_non_negative_decimal(raw, field)?;
    if !dec.fract().is_zero() {
        return Err(format!("meritz_fractional_{field}"));
    }
    u64::try_from(dec).map_err(|_| format!("meritz_overflow_{field}"))
}

pub(crate) fn decimal_to_qty(dec: Decimal, field: &str) -> Result<Qty, String> {
    Qty::parse(&dec.normalize().to_string()).map_err(|_| format!("meritz_invalid_qty_{field}"))
}

pub(crate) use crate::adapters::meritz::overseas_market::{
    classify_us_overseas_row, OverseasRowScope,
};

pub(crate) fn parse_positive_whole_qty(qty: &Qty, err_code: &str) -> Result<u64, String> {
    let dec = parse_strict_decimal(&qty.value()).ok_or_else(|| err_code.to_owned())?;
    if dec <= Decimal::ZERO || !dec.fract().is_zero() {
        return Err(err_code.to_owned());
    }
    u64::try_from(dec).map_err(|_| err_code.to_owned())
}

pub(crate) fn decimal_to_price(
    dec: Decimal,
    currency: &Currency,
    field: &str,
) -> Result<Price, String> {
    Price::parse(&dec.normalize().to_string(), currency.clone())
        .map_err(|_| format!("meritz_invalid_price_{field}"))
}

pub(crate) fn decimal_to_money(
    dec: Decimal,
    currency: &Currency,
    field: &str,
) -> Result<Money, String> {
    Money::parse(&dec.normalize().to_string(), currency.clone())
        .map_err(|_| format!("meritz_invalid_money_{field}"))
}

/// Formats a `Decimal` in plain fixed notation (no scientific notation).
pub(crate) fn format_plain_decimal(dec: Decimal) -> String {
    dec.normalize().to_string()
}

/// Percent-encodes a query/form component per RFC 3986, preserving trailing spaces verbatim
/// (`tr_cont_key` carries trailing spaces that Meritz requires byte-for-byte).
pub(crate) fn percent_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(hex_upper(byte >> 4));
            out.push(hex_upper(byte & 0x0f));
        }
    }
    out
}

fn hex_upper(nibble: u8) -> char {
    match nibble {
        0..=9 => char::from(b'0' + nibble),
        10..=15 => char::from(b'A' + (nibble - 10)),
        _ => '0',
    }
}

pub(crate) fn encode_query_string(params: &[(&str, String)]) -> String {
    let mut out = String::new();
    for (idx, (k, v)) in params.iter().enumerate() {
        if idx > 0 {
            out.push('&');
        }
        out.push_str(&percent_encode_component(k));
        out.push('=');
        out.push_str(&percent_encode_component(v));
    }
    out
}
