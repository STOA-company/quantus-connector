//! Strict parsers for Binance balances, 24hr tickers, and order book depth snapshots.
use std::collections::BTreeSet;

use qb_types::{time::UtcInstant, Currency, Money, Observed, Price, Qty};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    adapters::binance::{
        read_parse_helpers::{
            ms_to_utc_instant, parse_optional_non_negative_i64, parse_required_positive_i64,
            required_non_empty_str,
        },
        types::{
            format_plain_decimal, BinanceOrderBookLevel, BinanceOrderBookSnapshot,
            ParsedBinanceSymbol,
        },
    },
    core::{
        parse_strict_decimal, AssetBalance, AvailableBalanceSemantics, BalanceSnapshot, Market,
        Product, Quote, Venue,
    },
};

pub(crate) fn parse_balances_payload(
    product: Product,
    payload: &Value,
    observed_at: UtcInstant,
) -> Observed<BalanceSnapshot> {
    let parsed = match product {
        Product::Spot => parse_spot_balance_entries(payload),
        Product::Linear => parse_linear_balance_entries(payload),
        Product::Future | Product::Option => Err("unsupported_binance_product".to_owned()),
    };
    match parsed.and_then(|entries| reject_duplicate_assets(entries, payload)) {
        Ok(entries) => Observed::Known(BalanceSnapshot {
            provider: Venue::Binance,
            market: Market::Crypto,
            product,
            entries,
            available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
            observed_at,
        }),
        Err(reason) => Observed::Unknown { reason },
    }
}

/// Checks raw rows, so a repeated asset is refused even when one of the rows is zero.
fn reject_duplicate_assets(
    entries: Vec<AssetBalance>,
    payload: &Value,
) -> Result<Vec<AssetBalance>, String> {
    let rows = payload
        .get("balances")
        .unwrap_or(payload)
        .as_array()
        .ok_or_else(|| "binance_balance_rows_missing".to_owned())?;
    let mut seen = BTreeSet::new();
    for row in rows {
        if !seen.insert(row.get("asset").and_then(Value::as_str)) {
            return Err("binance_balance_duplicate_asset".to_owned());
        }
    }
    Ok(entries)
}

fn parse_non_negative_money(
    raw: Option<&Value>,
    currency: &Currency,
    field: &str,
) -> Result<(Decimal, Money), String> {
    let text = raw
        .and_then(Value::as_str)
        .ok_or_else(|| format!("binance_missing_or_non_string_{field}"))?;
    let decimal =
        parse_strict_decimal(text).ok_or_else(|| format!("binance_invalid_decimal_{field}"))?;
    if decimal < Decimal::ZERO {
        return Err(format!("binance_negative_{field}"));
    }
    let money = Money::parse(text, currency.clone())
        .map_err(|_| format!("binance_invalid_money_{field}"))?;
    Ok((decimal, money))
}

fn parse_spot_balance_entries(payload: &Value) -> Result<Vec<AssetBalance>, String> {
    let rows = payload
        .as_object()
        .and_then(|obj| obj.get("balances"))
        .and_then(Value::as_array)
        .ok_or_else(|| "binance_spot_missing_balances".to_owned())?;
    let mut entries = Vec::new();
    for row in rows {
        let obj = row
            .as_object()
            .ok_or_else(|| "binance_spot_non_object_row".to_owned())?;
        let asset_text = required_non_empty_str(obj, "asset", "binance_spot_missing_asset")?;
        let currency =
            Currency::new(asset_text).map_err(|_| "binance_spot_invalid_asset".to_owned())?;
        let (free_dec, free) = parse_non_negative_money(obj.get("free"), &currency, "free")?;
        let (locked_dec, locked) =
            parse_non_negative_money(obj.get("locked"), &currency, "locked")?;
        if !free_dec.is_zero() || !locked_dec.is_zero() {
            entries.push(AssetBalance {
                asset: currency,
                free,
                locked,
            });
        }
    }
    Ok(entries)
}

fn parse_linear_balance_entries(payload: &Value) -> Result<Vec<AssetBalance>, String> {
    let rows = payload
        .as_array()
        .ok_or_else(|| "binance_linear_expected_array".to_owned())?;
    let mut entries = Vec::new();
    for row in rows {
        let obj = row
            .as_object()
            .ok_or_else(|| "binance_linear_non_object_row".to_owned())?;
        let asset_text = required_non_empty_str(obj, "asset", "binance_linear_missing_asset")?;
        let currency =
            Currency::new(asset_text).map_err(|_| "binance_linear_invalid_asset".to_owned())?;
        let (balance_dec, balance) =
            parse_non_negative_money(obj.get("balance"), &currency, "balance")?;
        let (avail_dec, free) =
            parse_non_negative_money(obj.get("availableBalance"), &currency, "availableBalance")?;
        if avail_dec > balance_dec {
            return Err("binance_linear_negative_locked".to_owned());
        }
        let locked = balance
            .checked_sub(&free)
            .map_err(|_| "binance_linear_locked_sub_failed".to_owned())?;
        if !balance_dec.is_zero() || !avail_dec.is_zero() {
            entries.push(AssetBalance {
                asset: currency,
                free,
                locked,
            });
        }
    }
    Ok(entries)
}

pub(crate) fn parse_ticker_quote(
    payload: &Value,
    product: Product,
    parsed: &ParsedBinanceSymbol,
    reference: UtcInstant,
) -> Observed<Quote> {
    let Some(obj) = payload.as_object() else {
        return Observed::Unknown {
            reason: "binance_ticker_not_object".to_owned(),
        };
    };
    let Some(row_sym) = obj.get("symbol").and_then(Value::as_str) else {
        return Observed::Unknown {
            reason: "binance_ticker_missing_symbol".to_owned(),
        };
    };
    if row_sym != parsed.native {
        return Observed::Unknown {
            reason: "binance_ticker_symbol_mismatch".to_owned(),
        };
    }
    let Some(close_time_ms) = parse_required_positive_i64(obj.get("closeTime")) else {
        return Observed::Unknown {
            reason: "binance_ticker_missing_or_invalid_close_time".to_owned(),
        };
    };
    let Some(observed_at) = ms_to_utc_instant(reference, close_time_ms) else {
        return Observed::Unknown {
            reason: "binance_ticker_invalid_close_time".to_owned(),
        };
    };
    let Some(price_dec) = obj
        .get("lastPrice")
        .and_then(Value::as_str)
        .and_then(parse_strict_decimal)
        .filter(|v| *v > Decimal::ZERO)
    else {
        return Observed::Unknown {
            reason: "binance_ticker_invalid_last_price".to_owned(),
        };
    };
    let Ok(currency) = Currency::new(&parsed.quote) else {
        return Observed::Unknown {
            reason: "binance_ticker_invalid_currency".to_owned(),
        };
    };
    let Ok(price) = Price::parse(&format_plain_decimal(price_dec), currency) else {
        return Observed::Unknown {
            reason: "binance_ticker_invalid_last_price".to_owned(),
        };
    };
    Observed::Known(Quote {
        provider: Venue::Binance,
        market: Market::Crypto,
        product,
        symbol: parsed.canonical.clone(),
        price,
        observed_at,
    })
}

pub(crate) fn parse_order_book(
    payload: &Value,
    product: Product,
    parsed: &ParsedBinanceSymbol,
    observed_at: UtcInstant,
) -> Observed<BinanceOrderBookSnapshot> {
    match parse_order_book_inner(payload, product, parsed, observed_at) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_order_book_inner(
    payload: &Value,
    product: Product,
    parsed: &ParsedBinanceSymbol,
    observed_at: UtcInstant,
) -> Result<BinanceOrderBookSnapshot, String> {
    let obj = payload
        .as_object()
        .ok_or_else(|| "binance_depth_not_object".to_owned())?;
    let currency =
        Currency::new(&parsed.quote).map_err(|_| "binance_depth_invalid_currency".to_owned())?;
    let last_update_id = match obj.get("lastUpdateId") {
        None | Some(Value::Null) => None,
        Some(v) => Some(parse_optional_non_negative_i64(Some(v), "last_update_id")?),
    };
    let bids = parse_book_side(obj.get("bids"), &currency, "bids")?;
    let asks = parse_book_side(obj.get("asks"), &currency, "asks")?;
    Ok(BinanceOrderBookSnapshot {
        symbol: parsed.canonical.clone(),
        native_symbol: parsed.native.clone(),
        product,
        last_update_id,
        bids,
        asks,
        observed_at,
    })
}

fn parse_book_side(
    raw: Option<&Value>,
    currency: &Currency,
    side_name: &str,
) -> Result<Vec<BinanceOrderBookLevel>, String> {
    let rows = raw
        .and_then(Value::as_array)
        .ok_or_else(|| format!("binance_depth_missing_{side_name}"))?;
    let mut levels = Vec::with_capacity(rows.len());
    for row in rows {
        let pair = row
            .as_array()
            .ok_or_else(|| format!("binance_depth_invalid_{side_name}_level"))?;
        let (Some(px_val), Some(qty_val)) = (pair.first(), pair.get(1)) else {
            return Err(format!("binance_depth_invalid_{side_name}_level"));
        };
        let px_dec = px_val
            .as_str()
            .and_then(parse_strict_decimal)
            .filter(|v| *v > Decimal::ZERO)
            .ok_or_else(|| format!("binance_depth_invalid_{side_name}_price"))?;
        let qty_dec = qty_val
            .as_str()
            .and_then(parse_strict_decimal)
            .filter(|v| *v > Decimal::ZERO)
            .ok_or_else(|| format!("binance_depth_invalid_{side_name}_qty"))?;
        let price = Price::parse(&format_plain_decimal(px_dec), currency.clone())
            .map_err(|_| format!("binance_depth_invalid_{side_name}_price"))?;
        let qty = Qty::parse(&format_plain_decimal(qty_dec))
            .map_err(|_| format!("binance_depth_invalid_{side_name}_qty"))?;
        levels.push(BinanceOrderBookLevel { price, qty });
    }
    Ok(levels)
}
