//! Strict exact-Decimal parsers for Bitget tickers, rules, funding, balances, positions, leverage.
use std::time::Duration;

use qb_types::{time::UtcInstant, Currency, Money, Observed, Price};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::bitget::{
        errors::BitgetEnvelope,
        types::{
            bitget_format_plain_decimal, BitgetFundingRate, BitgetMarketRule, ParsedBitgetSymbol,
        },
    },
    core::{parse_strict_decimal, Market, Product, Quote, Venue},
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

pub(crate) fn first_data_object(data: &Value) -> Option<&Map<String, Value>> {
    match data {
        Value::Array(rows) => rows.first().and_then(Value::as_object),
        Value::Object(obj) => Some(obj),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => None,
    }
}

pub(crate) fn parse_ticker_quote(
    env: &BitgetEnvelope,
    product: Product,
    parsed: &ParsedBitgetSymbol,
    reference: UtcInstant,
) -> Observed<Quote> {
    let Some(first) = first_data_object(&env.data) else {
        return Observed::Unknown {
            reason: "bitget_ticker_empty_or_missing_data".to_owned(),
        };
    };
    if let Some(row_sym) = first.get("symbol").and_then(Value::as_str) {
        if row_sym != parsed.native {
            return Observed::Unknown {
                reason: "bitget_ticker_symbol_mismatch".to_owned(),
            };
        }
    }
    let time_ms = parse_optional_i64(first.get("ts"))
        .filter(|v| *v > 0)
        .or(env.request_time_ms);
    let Some(observed_at) = time_ms.and_then(|ms| ms_to_utc_instant(reference, ms)) else {
        return Observed::Unknown {
            reason: "bitget_ticker_invalid_or_missing_ts".to_owned(),
        };
    };
    let Some(price_dec) = parse_value_decimal(first.get("lastPr")).filter(|v| *v > Decimal::ZERO)
    else {
        return Observed::Unknown {
            reason: "bitget_ticker_invalid_last_price".to_owned(),
        };
    };
    let Ok(currency) = Currency::new(&parsed.quote) else {
        return Observed::Unknown {
            reason: "bitget_ticker_invalid_currency".to_owned(),
        };
    };
    let Ok(price) = Price::parse(&bitget_format_plain_decimal(price_dec), currency) else {
        return Observed::Unknown {
            reason: "bitget_ticker_invalid_last_price".to_owned(),
        };
    };
    Observed::Known(Quote {
        provider: Venue::Bitget,
        market: Market::Crypto,
        product,
        symbol: parsed.canonical.clone(),
        price,
        observed_at,
    })
}

pub(crate) fn parse_market_rules(
    env: &BitgetEnvelope,
    product: Product,
    filter_native: Option<&str>,
    observed_at: UtcInstant,
) -> Observed<Vec<BitgetMarketRule>> {
    let Some(rows) = env.data.as_array() else {
        return Observed::Unknown {
            reason: "bitget_markets_missing_array".to_owned(),
        };
    };
    let mut rules = Vec::new();
    for row in rows {
        let Some(obj) = row.as_object() else {
            return Observed::Unknown {
                reason: "bitget_market_row_non_object".to_owned(),
            };
        };
        let rule = match parse_single_market_rule(obj, product, observed_at) {
            Ok(r) => r,
            Err(reason) => return Observed::Unknown { reason },
        };
        if filter_native.is_none_or(|wanted| rule.native_symbol == wanted) {
            rules.push(rule);
        }
    }
    if filter_native.is_some() && rules.is_empty() {
        return Observed::Unknown {
            reason: "bitget_market_rule_symbol_not_found".to_owned(),
        };
    }
    Observed::Known(rules)
}

fn parse_single_market_rule(
    obj: &Map<String, Value>,
    product: Product,
    observed_at: UtcInstant,
) -> Result<BitgetMarketRule, String> {
    let native = required_non_empty(obj, "symbol", "bitget_market_missing_symbol")?;
    let base = required_non_empty(obj, "baseCoin", "bitget_market_missing_base")?;
    let quote = required_non_empty(obj, "quoteCoin", "bitget_market_missing_quote")?;
    let min_notional = parse_optional_positive_decimal(obj.get("minTradeUSDT"))?;
    let (symbol, price_tick, amount_step, min_qty, active) = match product {
        Product::Linear => {
            let tick = parse_linear_tick(obj)?;
            let step = parse_optional_positive_decimal(obj.get("sizeMultiplier"))?;
            let min_q = parse_optional_positive_decimal(obj.get("minTradeNum"))?;
            let active = obj.get("symbolStatus").and_then(Value::as_str) == Some("normal");
            (format!("{base}/{quote}:{quote}"), tick, step, min_q, active)
        }
        Product::Spot => {
            let tick = parse_precision_step(obj.get("pricePrecision"))?;
            let step = parse_precision_step(obj.get("quantityPrecision"))?;
            let min_q = parse_optional_positive_decimal(obj.get("minTradeAmount"))?;
            let active = obj.get("status").and_then(Value::as_str) == Some("online");
            (format!("{base}/{quote}"), tick, step, min_q, active)
        }
        Product::Future | Product::Option => {
            return Err("unsupported_bitget_product".to_owned());
        }
    };
    Ok(BitgetMarketRule {
        symbol,
        native_symbol: native,
        base,
        quote,
        price_tick,
        amount_step,
        min_qty,
        min_notional,
        active,
        observed_at,
    })
}

fn parse_linear_tick(obj: &Map<String, Value>) -> Result<Option<Decimal>, String> {
    let Some(base_step) = parse_precision_step(obj.get("pricePlace"))? else {
        return Ok(None);
    };
    let end_step = parse_optional_positive_decimal(obj.get("priceEndStep"))?;
    match end_step {
        Some(mult) => mult
            .checked_mul(base_step)
            .map(|v| Some(v.normalize()))
            .ok_or_else(|| "bitget_market_tick_overflow".to_owned()),
        None => Ok(Some(base_step)),
    }
}

fn parse_precision_step(raw: Option<&Value>) -> Result<Option<Decimal>, String> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if matches!(val, Value::Null) || val.as_str().is_some_and(|s| s.trim().is_empty()) {
        return Ok(None);
    }
    let scale = parse_optional_i64(Some(val))
        .and_then(|n| u32::try_from(n).ok())
        .filter(|s| *s <= 18)
        .ok_or_else(|| "bitget_market_invalid_precision".to_owned())?;
    Ok(Some(Decimal::new(1, scale).normalize()))
}

pub(crate) fn parse_funding_rate(
    env: &BitgetEnvelope,
    canonical_symbol: &str,
    observed_at: UtcInstant,
) -> Observed<BitgetFundingRate> {
    let Some(obj) = first_data_object(&env.data) else {
        return Observed::Unknown {
            reason: "bitget_funding_missing_data".to_owned(),
        };
    };
    let Some(rate) = parse_value_decimal(obj.get("fundingRate")) else {
        return Observed::Unknown {
            reason: "bitget_funding_invalid_rate".to_owned(),
        };
    };
    let interval_hours = match obj.get("fundingRateInterval") {
        None | Some(Value::Null) => 8,
        Some(Value::String(s)) if s.trim().is_empty() => 8,
        Some(raw) => match parse_optional_i64(Some(raw)).and_then(|v| u32::try_from(v).ok()) {
            Some(h) if h > 0 => h,
            _ => {
                return Observed::Unknown {
                    reason: "bitget_funding_invalid_interval".to_owned(),
                };
            }
        },
    };
    let next_funding_time_ms = parse_optional_i64(obj.get("nextUpdate")).unwrap_or(0);
    Observed::Known(BitgetFundingRate {
        symbol: canonical_symbol.to_owned(),
        rate: rate.normalize(),
        interval_hours,
        next_funding_time_ms,
        observed_at,
    })
}

pub(crate) use crate::adapters::bitget::read_account_parse::{
    parse_balances_linear_v2, parse_balances_spot_v2, parse_balances_uta_v3,
    parse_leverage_snapshot, parse_positions_v2, parse_positions_v3,
};

pub(crate) fn parse_value_decimal(raw: Option<&Value>) -> Option<Decimal> {
    match raw? {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            parse_strict_decimal(trimmed)
        }
        Value::Number(num) => parse_strict_decimal(&num.to_string()),
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
    }
}

pub(crate) fn parse_non_negative_decimal_or_zero(raw: Option<&Value>) -> Result<Decimal, ()> {
    match raw {
        None | Some(Value::Null) => Ok(Decimal::ZERO),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(Decimal::ZERO),
        other => parse_value_decimal(other)
            .filter(|v| *v >= Decimal::ZERO)
            .ok_or(()),
    }
}

pub(crate) fn parse_optional_positive_decimal(
    raw: Option<&Value>,
) -> Result<Option<Decimal>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        other => {
            let dec = parse_value_decimal(other)
                .ok_or_else(|| "bitget_invalid_decimal_field".to_owned())?;
            if dec <= Decimal::ZERO {
                Ok(None)
            } else {
                Ok(Some(dec.normalize()))
            }
        }
    }
}

pub(crate) fn parse_optional_positive_price(
    raw: Option<&Value>,
    currency: &Currency,
) -> Result<Option<Price>, String> {
    let Some(dec) = parse_optional_positive_decimal(raw)? else {
        return Ok(None);
    };
    Price::parse(&bitget_format_plain_decimal(dec), currency.clone())
        .map(Some)
        .map_err(|_| "bitget_invalid_price_field".to_owned())
}

pub(crate) fn parse_optional_money(
    raw: Option<&Value>,
    currency: &Currency,
) -> Result<Option<Money>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        other => {
            let dec = parse_value_decimal(other)
                .ok_or_else(|| "bitget_invalid_money_field".to_owned())?;
            Money::parse(&bitget_format_plain_decimal(dec), currency.clone())
                .map(Some)
                .map_err(|_| "bitget_invalid_money_field".to_owned())
        }
    }
}

pub(crate) fn parse_optional_i64(raw: Option<&Value>) -> Option<i64> {
    match raw? {
        Value::Number(num) => num.as_i64(),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            let unsigned = trimmed.strip_prefix('-').unwrap_or(trimmed);
            if unsigned.is_empty() || !unsigned.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            trimmed.parse::<i64>().ok()
        }
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
    }
}

pub(crate) fn required_non_empty(
    obj: &Map<String, Value>,
    key: &str,
    err_code: &str,
) -> Result<String, String> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| err_code.to_owned())
}
