//! Strict parsers for Toss Securities quote, balances, and US funding snapshot responses.
use qb_types::{time::UtcInstant, Currency, Money, Observed, Price};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::toss::{
        env::market_currency_str,
        types::{format_toss_decimal, TossFundingSnapshot},
    },
    core::{
        parse_strict_decimal, AssetBalance, AvailableBalanceSemantics, BalanceSnapshot, Market,
        Product, Quote, Venue,
    },
};

pub(crate) fn parse_toss_quote(
    prices_val: &Value,
    book_val: &Value,
    market: Market,
    expected_symbol: &str,
    observed_at: UtcInstant,
) -> Observed<Quote> {
    match parse_toss_quote_inner(prices_val, book_val, market, expected_symbol, observed_at) {
        Ok(quote) => Observed::Known(quote),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_toss_quote_inner(
    prices_val: &Value,
    book_val: &Value,
    market: Market,
    expected_symbol: &str,
    observed_at: UtcInstant,
) -> Result<Quote, String> {
    let rows = prices_val
        .as_array()
        .ok_or_else(|| "toss_prices_not_array".to_owned())?;
    if rows.len() != 1 {
        return Err("toss_prices_unexpected_count".to_owned());
    }
    let price_row = rows
        .first()
        .and_then(Value::as_object)
        .ok_or_else(|| "toss_price_row_not_object".to_owned())?;
    if price_row.get("symbol").and_then(Value::as_str) != Some(expected_symbol) {
        return Err("toss_quote_symbol_mismatch".to_owned());
    }
    let book_obj = book_val
        .as_object()
        .ok_or_else(|| "toss_orderbook_not_object".to_owned())?;
    if market == Market::Us {
        if price_row.get("currency").and_then(Value::as_str) != Some("USD") {
            return Err("toss_us_quote_currency_mismatch".to_owned());
        }
        if book_obj.get("currency").and_then(Value::as_str) != Some("USD") {
            return Err("toss_us_orderbook_currency_mismatch".to_owned());
        }
    } else if [price_row.get("currency"), book_obj.get("currency")]
        .into_iter()
        .flatten()
        .any(|ccy| !ccy.is_null() && ccy.as_str() != Some("KRW"))
    {
        return Err("toss_kr_quote_currency_mismatch".to_owned());
    }
    validate_orderbook_side(book_obj.get("bids"), "bids")?;
    validate_orderbook_side(book_obj.get("asks"), "asks")?;

    let last_dec = parse_positive_decimal_field(price_row, "lastPrice", "last_price")?;
    let ccy_code = market_currency_str(market).map_err(|_| "unsupported_market".to_owned())?;
    let currency = Currency::new(ccy_code).map_err(|_| "toss_quote_invalid_currency".to_owned())?;
    let price = Price::parse(&format_toss_decimal(last_dec), currency)
        .map_err(|_| "toss_quote_invalid_last_price".to_owned())?;
    Ok(Quote {
        provider: Venue::Toss,
        market,
        product: Product::Spot,
        symbol: expected_symbol.to_owned(),
        price,
        observed_at,
    })
}

fn validate_orderbook_side(raw: Option<&Value>, label: &str) -> Result<(), String> {
    let levels = raw
        .and_then(Value::as_array)
        .ok_or_else(|| format!("toss_orderbook_missing_{label}"))?;
    let Some(top) = levels.first() else {
        return Ok(());
    };
    let top_obj = top
        .as_object()
        .ok_or_else(|| format!("toss_orderbook_invalid_{label}_entry"))?;
    let Some(raw_px) = top_obj.get("price") else {
        return Err(format!("toss_orderbook_missing_{label}_price"));
    };
    match raw_px {
        Value::Null => Ok(()),
        Value::String(text) if text.trim().is_empty() => Ok(()),
        Value::String(text) => {
            let dec = parse_strict_decimal(text)
                .ok_or_else(|| format!("toss_orderbook_invalid_{label}_price"))?;
            if dec < Decimal::ZERO {
                return Err(format!("toss_orderbook_negative_{label}_price"));
            }
            Ok(())
        }
        Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_) => {
            Err(format!("toss_orderbook_invalid_{label}_price"))
        }
    }
}

pub(crate) fn parse_toss_balances(
    holdings_val: &Value,
    cash_val: &Value,
    market: Market,
    observed_at: UtcInstant,
) -> Observed<BalanceSnapshot> {
    match parse_toss_balances_inner(holdings_val, cash_val, market, observed_at) {
        Ok(snapshot) => Observed::Known(snapshot),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_toss_balances_inner(
    holdings_val: &Value,
    cash_val: &Value,
    market: Market,
    observed_at: UtcInstant,
) -> Result<BalanceSnapshot, String> {
    let expected_ccy = market_currency_str(market).map_err(|_| "unsupported_market".to_owned())?;
    let cash_obj = cash_val
        .as_object()
        .ok_or_else(|| "toss_buying_power_not_object".to_owned())?;
    if cash_obj.get("currency").and_then(Value::as_str) != Some(expected_ccy) {
        return Err("toss_buying_power_currency_mismatch".to_owned());
    }
    let cash_dec =
        parse_non_negative_decimal_field(cash_obj, "cashBuyingPower", "cash_buying_power")?;

    let holdings_obj = holdings_val
        .as_object()
        .ok_or_else(|| "toss_holdings_not_object".to_owned())?;
    let items = holdings_obj
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| "toss_holdings_missing_items".to_owned())?;
    let amount_obj = holdings_obj
        .get("marketValue")
        .and_then(Value::as_object)
        .and_then(|mv| mv.get("amount"))
        .and_then(Value::as_object)
        .ok_or_else(|| "toss_holdings_missing_market_value".to_owned())?;
    let ccy_key = if market == Market::Us { "usd" } else { "krw" };
    let pos_dec = parse_holdings_market_value(amount_obj.get(ccy_key), market, items)?;

    let currency =
        Currency::new(expected_ccy).map_err(|_| "toss_balance_invalid_currency".to_owned())?;
    let free = Money::parse(&format_toss_decimal(cash_dec), currency.clone())
        .map_err(|_| "toss_balance_invalid_free".to_owned())?;
    let locked = Money::parse(&format_toss_decimal(pos_dec), currency.clone())
        .map_err(|_| "toss_balance_invalid_position_value".to_owned())?;
    Ok(BalanceSnapshot {
        provider: Venue::Toss,
        market,
        product: Product::Spot,
        entries: vec![AssetBalance {
            asset: currency,
            free,
            locked,
        }],
        available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
        observed_at,
    })
}

fn parse_holdings_market_value(
    raw: Option<&Value>,
    market: Market,
    items: &[Value],
) -> Result<Decimal, String> {
    match raw {
        Some(Value::String(text)) => {
            let dec = parse_strict_decimal(text)
                .ok_or_else(|| "toss_holdings_invalid_market_value".to_owned())?;
            if dec < Decimal::ZERO {
                return Err("toss_holdings_negative_market_value".to_owned());
            }
            Ok(dec)
        }
        Some(Value::Null) => {
            let only_kr_holdings = items
                .iter()
                .all(|item| item.get("marketCountry").and_then(Value::as_str) == Some("KR"));
            if market == Market::Us && only_kr_holdings {
                Ok(Decimal::ZERO)
            } else {
                Err("toss_holdings_null_market_value".to_owned())
            }
        }
        None | Some(Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
            Err("toss_holdings_missing_market_value_amount".to_owned())
        }
    }
}

pub(crate) fn parse_toss_funding_snapshot(
    usd_val: &Value,
    krw_val: &Value,
    rate_val: &Value,
    observed_at: UtcInstant,
) -> Observed<TossFundingSnapshot> {
    match parse_toss_funding_inner(usd_val, krw_val, rate_val, observed_at) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_toss_funding_inner(
    usd_val: &Value,
    krw_val: &Value,
    rate_val: &Value,
    observed_at: UtcInstant,
) -> Result<TossFundingSnapshot, String> {
    let usd_obj = usd_val
        .as_object()
        .ok_or_else(|| "toss_usd_buying_power_not_object".to_owned())?;
    let krw_obj = krw_val
        .as_object()
        .ok_or_else(|| "toss_krw_buying_power_not_object".to_owned())?;
    let rate_obj = rate_val
        .as_object()
        .ok_or_else(|| "toss_exchange_rate_not_object".to_owned())?;
    if usd_obj.get("currency").and_then(Value::as_str) != Some("USD")
        || krw_obj.get("currency").and_then(Value::as_str) != Some("KRW")
    {
        return Err("toss_funding_currency_mismatch".to_owned());
    }
    if rate_obj.get("baseCurrency").and_then(Value::as_str) != Some("USD")
        || rate_obj.get("quoteCurrency").and_then(Value::as_str) != Some("KRW")
    {
        return Err("toss_exchange_rate_currency_mismatch".to_owned());
    }
    let usd_bp = parse_non_negative_decimal_field(usd_obj, "cashBuyingPower", "usd_buying_power")?;
    let krw_bp = parse_non_negative_decimal_field(krw_obj, "cashBuyingPower", "krw_buying_power")?;
    let fx_rate = parse_positive_decimal_field(rate_obj, "rate", "usd_krw_rate")?;

    let usd_ccy = Currency::new("USD").map_err(|_| "toss_invalid_usd".to_owned())?;
    let krw_ccy = Currency::new("KRW").map_err(|_| "toss_invalid_krw".to_owned())?;
    Ok(TossFundingSnapshot {
        provider: Venue::Toss,
        market: Market::Us,
        usd_buying_power: Money::parse(&format_toss_decimal(usd_bp), usd_ccy)
            .map_err(|_| "toss_invalid_usd_buying_power".to_owned())?,
        krw_buying_power: Money::parse(&format_toss_decimal(krw_bp), krw_ccy)
            .map_err(|_| "toss_invalid_krw_buying_power".to_owned())?,
        usd_krw_rate: fx_rate,
        observed_at,
    })
}

fn parse_positive_decimal_field(
    obj: &Map<String, Value>,
    key: &str,
    label: &str,
) -> Result<Decimal, String> {
    let text = obj
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("toss_missing_{label}"))?;
    let dec = parse_strict_decimal(text).ok_or_else(|| format!("toss_invalid_{label}"))?;
    if dec <= Decimal::ZERO {
        return Err(format!("toss_non_positive_{label}"));
    }
    Ok(dec)
}

fn parse_non_negative_decimal_field(
    obj: &Map<String, Value>,
    key: &str,
    label: &str,
) -> Result<Decimal, String> {
    let text = obj
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("toss_missing_{label}"))?;
    let dec = parse_strict_decimal(text).ok_or_else(|| format!("toss_invalid_{label}"))?;
    if dec < Decimal::ZERO {
        return Err(format!("toss_negative_{label}"));
    }
    Ok(dec)
}
