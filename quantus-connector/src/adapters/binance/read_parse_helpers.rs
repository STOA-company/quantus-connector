//! Shared strict JSON primitive, timestamp, ID, and Decimal parsers for Binance responses.
use std::time::Duration;

use qb_types::{time::UtcInstant, Currency, Money, Price, Qty};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::binance::types::{format_plain_decimal, BinancePositionSide},
    core::{is_safe_identifier, parse_strict_decimal},
    order::OrderSide,
};

const MAX_VALID_UNIX_MS: i64 = 253_402_300_799_999;

/// Converts positive Unix milliseconds to [`UtcInstant`] relative to `reference`.
pub(crate) fn ms_to_utc_instant(reference: UtcInstant, time_ms: i64) -> Option<UtcInstant> {
    if time_ms <= 0 || time_ms > MAX_VALID_UNIX_MS {
        return None;
    }
    let target_nanos = i128::from(time_ms).checked_mul(1_000_000)?;
    let ref_dt = reference.utc();
    let ref_nanos = ref_dt.unix_timestamp_nanos();
    let shifted = if target_nanos >= ref_nanos {
        let diff = u128::try_from(target_nanos.checked_sub(ref_nanos)?).ok()?;
        let secs = u64::try_from(diff / 1_000_000_000).ok()?;
        let nanos = u32::try_from(diff % 1_000_000_000).ok()?;
        ref_dt + Duration::new(secs, nanos)
    } else {
        let diff = u128::try_from(ref_nanos.checked_sub(target_nanos)?).ok()?;
        let secs = u64::try_from(diff / 1_000_000_000).ok()?;
        let nanos = u32::try_from(diff % 1_000_000_000).ok()?;
        ref_dt - Duration::new(secs, nanos)
    };
    UtcInstant::from_offset(shifted).ok()
}

/// Parses a Binance identifier returned either as a JSON integer (`orderId: 123`) or string (`"123"`).
pub(crate) fn parse_id_value(raw: Option<&Value>, err: &str) -> Result<String, String> {
    match raw {
        Some(Value::Number(num)) => num
            .as_u64()
            .filter(|v| *v > 0)
            .map(|v| v.to_string())
            .ok_or_else(|| err.to_owned()),
        Some(Value::String(s)) if is_safe_identifier(s) => Ok(s.clone()),
        Some(
            Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) | Value::String(_),
        )
        | None => Err(err.to_owned()),
    }
}

pub(crate) fn required_non_empty_str<'a>(
    obj: &'a Map<String, Value>,
    field: &str,
    err: &str,
) -> Result<&'a str, String> {
    obj.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err.to_owned())
}

pub(crate) fn optional_non_empty_str(
    raw: Option<&Value>,
    err: &str,
) -> Result<Option<String>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(err.to_owned()),
    }
}

pub(crate) fn parse_order_side(raw: Option<&Value>) -> Result<OrderSide, String> {
    match raw.and_then(Value::as_str) {
        Some("BUY") => Ok(OrderSide::Buy),
        Some("SELL") => Ok(OrderSide::Sell),
        _ => Err("binance_order_invalid_side".to_owned()),
    }
}

pub(crate) fn parse_optional_position_side(
    raw: Option<&Value>,
) -> Result<Option<BinancePositionSide>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) if s == "BOTH" => Ok(Some(BinancePositionSide::Both)),
        Some(Value::String(s)) if s == "LONG" => Ok(Some(BinancePositionSide::Long)),
        Some(Value::String(s)) if s == "SHORT" => Ok(Some(BinancePositionSide::Short)),
        Some(_) => Err("binance_invalid_position_side".to_owned()),
    }
}

pub(crate) fn parse_optional_bool(raw: Option<&Value>) -> Result<bool, String> {
    match raw {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::String(s)) if s == "true" => Ok(true),
        Some(Value::String(s)) if s == "false" || s.is_empty() => Ok(false),
        Some(_) => Err("binance_invalid_bool_field".to_owned()),
    }
}

pub(crate) fn parse_required_decimal(
    obj: &Map<String, Value>,
    field: &str,
    err: &str,
) -> Result<Decimal, String> {
    obj.get(field)
        .and_then(Value::as_str)
        .and_then(parse_strict_decimal)
        .ok_or_else(|| err.to_owned())
}

pub(crate) fn parse_optional_non_negative_decimal(
    raw: Option<&Value>,
    field: &str,
) -> Result<Option<Decimal>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
        Some(Value::String(text)) => {
            let dec =
                parse_strict_decimal(text).ok_or_else(|| format!("binance_invalid_{field}"))?;
            if dec < Decimal::ZERO {
                return Err(format!("binance_negative_{field}"));
            }
            Ok(Some(dec))
        }
        Some(_) => Err(format!("binance_non_string_{field}")),
    }
}

pub(crate) fn parse_optional_positive_decimal(
    raw: Option<&Value>,
    field: &str,
) -> Result<Option<Decimal>, String> {
    match parse_optional_non_negative_decimal(raw, field)? {
        Some(dec) if dec > Decimal::ZERO => Ok(Some(dec)),
        Some(_) | None => Ok(None),
    }
}

pub(crate) fn parse_optional_positive_price(
    raw: Option<&Value>,
    currency: &Currency,
    field: &str,
) -> Result<Option<Price>, String> {
    match parse_optional_positive_decimal(raw, field)? {
        Some(dec) => Price::parse(&format_plain_decimal(dec), currency.clone())
            .map(Some)
            .map_err(|_| format!("binance_invalid_{field}")),
        None => Ok(None),
    }
}

pub(crate) fn parse_optional_signed_money(
    raw: Option<&Value>,
    currency: &Currency,
    field: &str,
) -> Result<Option<Money>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
        Some(Value::String(text)) => {
            let dec =
                parse_strict_decimal(text).ok_or_else(|| format!("binance_invalid_{field}"))?;
            Money::parse(&format_plain_decimal(dec), currency.clone())
                .map(Some)
                .map_err(|_| format!("binance_invalid_{field}"))
        }
        Some(_) => Err(format!("binance_non_string_{field}")),
    }
}

pub(crate) fn parse_required_positive_i64(raw: Option<&Value>) -> Option<i64> {
    match raw {
        Some(Value::Number(n)) => n.as_i64().filter(|v| *v > 0),
        Some(Value::String(s)) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => {
            s.parse::<i64>().ok().filter(|v| *v > 0)
        }
        _ => None,
    }
}

pub(crate) fn parse_optional_non_negative_i64(
    raw: Option<&Value>,
    field: &str,
) -> Result<i64, String> {
    match raw {
        None | Some(Value::Null) => Ok(0),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(0),
        Some(Value::String(s)) => s
            .parse::<i64>()
            .map_err(|_| format!("binance_invalid_{field}"))
            .and_then(|v| {
                (v >= 0)
                    .then_some(v)
                    .ok_or_else(|| format!("binance_negative_{field}"))
            }),
        Some(Value::Number(n)) => n
            .as_i64()
            .filter(|v| *v >= 0)
            .ok_or_else(|| format!("binance_invalid_{field}")),
        Some(_) => Err(format!("binance_invalid_{field}")),
    }
}

pub(crate) fn decimal_to_qty(value: Decimal, label: &str) -> Result<Qty, String> {
    Qty::parse(&format_plain_decimal(value)).map_err(|_| format!("binance_invalid_{label}"))
}
