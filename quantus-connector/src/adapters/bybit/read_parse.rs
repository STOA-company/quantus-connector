//! Strict parsers for Bybit V5 market tickers, UTA wallet balances, account info, and shared helpers.
use std::{collections::BTreeSet, time::Duration};

use qb_types::{time::UtcInstant, Currency, Money, Observed, Price};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::bybit::{
        errors::{sanitize_bybit_text, BybitEnvelope},
        types::{product_category, BybitAccountConfig, BybitMarginMode, ParsedBybitSymbol},
    },
    core::{
        parse_strict_decimal, AssetBalance, AvailableBalanceSemantics, BalanceSnapshot,
        ConnectorError, Market, Product, Quote, Venue,
    },
};

const MAX_VALID_UNIX_MS: i64 = 253_402_300_799_999;

/// Converts positive Unix milliseconds to [`UtcInstant`] relative to `reference` without extra crates.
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

/// Spot and Linear share native symbols (`BTCUSDT`), so a reply for the other category is refused.
pub(crate) fn verify_category(env: &BybitEnvelope, expected: &str) -> Result<(), String> {
    match env.result.get("category") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::String(text)) if text.is_empty() || text == expected => Ok(()),
        Some(_) => Err("bybit_response_category_mismatch".to_owned()),
    }
}

pub(crate) fn extract_next_page_cursor(
    result: &Map<String, Value>,
) -> Result<Option<String>, String> {
    match result.get("nextPageCursor") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            if text.trim().is_empty() {
                Ok(None)
            } else {
                Ok(Some(text.clone()))
            }
        }
        Some(_) => Err("bybit_invalid_next_page_cursor".to_owned()),
    }
}

pub(crate) fn parse_ticker_quote(
    env: &BybitEnvelope,
    product: Product,
    parsed_symbol: &ParsedBybitSymbol,
    reference: UtcInstant,
) -> Observed<Quote> {
    if let Err(reason) = product_category(product)
        .map_err(|err| err.to_string())
        .and_then(|category| verify_category(env, category))
    {
        return Observed::Unknown { reason };
    }
    let Some(time_ms) = env.time_ms else {
        return Observed::Unknown {
            reason: "bybit_ticker_missing_or_zero_time".to_owned(),
        };
    };
    let Some(observed_at) = ms_to_utc_instant(reference, time_ms) else {
        return Observed::Unknown {
            reason: "bybit_ticker_invalid_time".to_owned(),
        };
    };
    let Some(first) = env
        .result
        .get("list")
        .and_then(Value::as_array)
        .and_then(|rows| rows.first())
        .and_then(Value::as_object)
    else {
        return Observed::Unknown {
            reason: "bybit_ticker_empty_or_missing_list".to_owned(),
        };
    };
    if first.get("symbol").and_then(Value::as_str) != Some(parsed_symbol.native.as_str()) {
        return Observed::Unknown {
            reason: "bybit_ticker_symbol_mismatch".to_owned(),
        };
    }
    let Some(price_dec) = first
        .get("lastPrice")
        .and_then(Value::as_str)
        .and_then(parse_strict_decimal)
        .filter(|v| *v > Decimal::ZERO)
    else {
        return Observed::Unknown {
            reason: "bybit_ticker_invalid_last_price".to_owned(),
        };
    };
    let Ok(currency) = Currency::new(&parsed_symbol.quote) else {
        return Observed::Unknown {
            reason: "bybit_ticker_invalid_currency".to_owned(),
        };
    };
    let Ok(price) = Price::parse(&price_dec.normalize().to_string(), currency) else {
        return Observed::Unknown {
            reason: "bybit_ticker_invalid_last_price".to_owned(),
        };
    };
    Observed::Known(Quote {
        provider: Venue::Bybit,
        market: Market::Crypto,
        product,
        symbol: parsed_symbol.canonical.clone(),
        price,
        observed_at,
    })
}

pub(crate) fn parse_uta_balances(
    env: &BybitEnvelope,
    product: Product,
    observed_at: UtcInstant,
) -> Observed<BalanceSnapshot> {
    let Some(accounts) = env.result.get("list").and_then(Value::as_array) else {
        return Observed::Unknown {
            reason: "bybit_balance_missing_list".to_owned(),
        };
    };
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    for account in accounts {
        let Some(coins) = account
            .as_object()
            .and_then(|obj| obj.get("coin"))
            .and_then(Value::as_array)
        else {
            return Observed::Unknown {
                reason: "bybit_balance_missing_coin_list".to_owned(),
            };
        };
        for coin_val in coins {
            let code = coin_val.get("coin").and_then(Value::as_str).unwrap_or("");
            if !seen.insert(code.to_ascii_uppercase()) {
                return Observed::Unknown {
                    reason: "bybit_balance_duplicate_coin".to_owned(),
                };
            }
            match parse_uta_coin_entry(coin_val) {
                Ok(Some(entry)) => entries.push(entry),
                Ok(None) => {}
                Err(reason) => return Observed::Unknown { reason },
            }
        }
    }
    Observed::Known(BalanceSnapshot {
        provider: Venue::Bybit,
        market: Market::Crypto,
        product,
        entries,
        available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
        observed_at,
    })
}

fn parse_uta_coin_entry(coin_val: &Value) -> Result<Option<AssetBalance>, String> {
    let obj = coin_val
        .as_object()
        .ok_or_else(|| "bybit_balance_non_object_coin".to_owned())?;
    let coin_str = obj
        .get("coin")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "bybit_balance_missing_coin".to_owned())?;
    let currency = Currency::new(coin_str.to_ascii_uppercase())
        .map_err(|_| "bybit_balance_invalid_coin".to_owned())?;
    let locked_dec =
        parse_optional_non_negative_decimal(obj.get("locked"), "locked")?.unwrap_or(Decimal::ZERO);
    let avail_opt = parse_optional_non_negative_decimal(
        obj.get("availableToWithdraw"),
        "available_to_withdraw",
    )?;
    let free_dec = match avail_opt {
        Some(avail) => avail,
        None => {
            let wallet_dec =
                parse_optional_non_negative_decimal(obj.get("walletBalance"), "wallet_balance")?
                    .ok_or_else(|| "bybit_balance_missing_available_and_wallet".to_owned())?;
            let diff = wallet_dec
                .checked_sub(locked_dec)
                .ok_or_else(|| "bybit_balance_sub_overflow".to_owned())?;
            if diff < Decimal::ZERO {
                Decimal::ZERO
            } else {
                diff
            }
        }
    };
    if free_dec.is_zero() && locked_dec.is_zero() {
        return Ok(None);
    }
    let free = Money::parse(&free_dec.normalize().to_string(), currency.clone())
        .map_err(|_| "bybit_balance_invalid_free_money".to_owned())?;
    let locked = Money::parse(&locked_dec.normalize().to_string(), currency.clone())
        .map_err(|_| "bybit_balance_invalid_locked_money".to_owned())?;
    Ok(Some(AssetBalance {
        asset: currency,
        free,
        locked,
    }))
}

pub(crate) fn parse_account_config(
    env: &BybitEnvelope,
    observed_at: UtcInstant,
) -> Result<Observed<BybitAccountConfig>, ConnectorError> {
    let Some(status_str) = extract_string_or_int(env.result.get("unifiedMarginStatus")) else {
        return Ok(Observed::Unknown {
            reason: "bybit_account_info_missing_unified_margin_status".to_owned(),
        });
    };
    if status_str == "1" {
        return Err(ConnectorError::unsupported(
            "bybit_classic_account_unsupported",
        ));
    }
    let Some(raw_mode) = env
        .result
        .get("marginMode")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    else {
        return Ok(Observed::Unknown {
            reason: "bybit_account_info_missing_margin_mode".to_owned(),
        });
    };
    let margin_mode = match raw_mode {
        "ISOLATED_MARGIN" => Some(BybitMarginMode::Isolated),
        "REGULAR_MARGIN" => Some(BybitMarginMode::Cross),
        "PORTFOLIO_MARGIN" => Some(BybitMarginMode::Portfolio),
        _ => None,
    };
    Ok(Observed::Known(BybitAccountConfig {
        unified_margin_status: status_str,
        raw_margin_mode: sanitize_bybit_text(raw_mode, 64),
        margin_mode,
        observed_at,
    }))
}

fn extract_string_or_int(raw: Option<&Value>) -> Option<String> {
    match raw {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Some(Value::Number(n)) => n.as_i64().map(|v| v.to_string()),
        _ => None,
    }
}

pub(crate) fn parse_optional_non_negative_decimal(
    raw: Option<&Value>,
    field: &str,
) -> Result<Option<Decimal>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
        Some(Value::String(text)) => {
            let dec = parse_strict_decimal(text).ok_or_else(|| format!("bybit_invalid_{field}"))?;
            if dec < Decimal::ZERO {
                return Err(format!("bybit_negative_{field}"));
            }
            Ok(Some(dec))
        }
        Some(_) => Err(format!("bybit_non_string_{field}")),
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
        Some(dec) => Price::parse(&dec.normalize().to_string(), currency.clone())
            .map(Some)
            .map_err(|_| format!("bybit_invalid_{field}")),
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
            let dec = parse_strict_decimal(text).ok_or_else(|| format!("bybit_invalid_{field}"))?;
            Money::parse(&dec.normalize().to_string(), currency.clone())
                .map(Some)
                .map_err(|_| format!("bybit_invalid_{field}"))
        }
        Some(_) => Err(format!("bybit_non_string_{field}")),
    }
}

pub(crate) fn parse_optional_non_negative_i64(
    raw: Option<&Value>,
    field: &str,
) -> Result<i64, String> {
    match raw {
        None | Some(Value::Null) => Ok(0),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(0),
        Some(Value::String(text)) => text
            .parse::<i64>()
            .map_err(|_| format!("bybit_invalid_{field}"))
            .and_then(|v| {
                (v >= 0)
                    .then_some(v)
                    .ok_or_else(|| format!("bybit_negative_{field}"))
            }),
        Some(Value::Number(num)) => num
            .as_i64()
            .filter(|v| *v >= 0)
            .ok_or_else(|| format!("bybit_invalid_{field}")),
        Some(_) => Err(format!("bybit_invalid_{field}")),
    }
}
