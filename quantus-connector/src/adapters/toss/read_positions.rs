//! Toss holdings grouping, cross-market collision checks, and sequential sellable allocation.
use std::collections::{BTreeMap, BTreeSet};

use qb_types::{time::UtcInstant, Currency, Money, Price};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::toss::{
        env::{market_country_str, market_currency_str},
        types::{
            floor_non_negative_u64, format_toss_decimal, parse_market_non_negative_qty,
            TossPositionSnapshot,
        },
    },
    core::{is_clean_text, parse_strict_decimal, Market, Venue},
};

type HoldingIdentity = (String, String, Option<String>);
pub(crate) type TossHoldingRow = Map<String, Value>;
pub(crate) type TossHoldingGroups = Vec<(String, Vec<TossHoldingRow>)>;

/// Groups Toss `holdings.items` by symbol for `market`:
/// - Rows repeated verbatim (every field equal) under `(symbol, marketCountry, currency)` count once.
/// - Rows differing in any field (quantity, price, currency, average cost, etc.) stay separate.
/// - If the same symbol appears in both `KR` and `US`, fails immediately (`toss_holdings_symbol_in_both_markets`)
///   so callers never merge cross-market holdings or issue ambiguous sellable queries.
pub(crate) fn group_toss_holdings(
    holdings_val: &Value,
    market: Market,
) -> Result<TossHoldingGroups, String> {
    let expected_country =
        market_country_str(market).map_err(|_| "unsupported_market".to_owned())?;
    let items = holdings_val
        .as_object()
        .and_then(|obj| obj.get("items"))
        .and_then(Value::as_array)
        .ok_or_else(|| "toss_holdings_missing_items".to_owned())?;

    let mut seen: BTreeMap<HoldingIdentity, Vec<Map<String, Value>>> = BTreeMap::new();
    let mut symbol_order: Vec<String> = Vec::new();
    let mut groups: BTreeMap<String, Vec<Map<String, Value>>> = BTreeMap::new();
    let mut other_market: BTreeSet<String> = BTreeSet::new();

    for item in items {
        let row = item
            .as_object()
            .ok_or_else(|| "toss_holding_row_not_object".to_owned())?;
        let symbol = row
            .get("symbol")
            .and_then(Value::as_str)
            .filter(|s| is_clean_text(s))
            .ok_or_else(|| "toss_holding_missing_symbol".to_owned())?;
        let country = row
            .get("marketCountry")
            .and_then(Value::as_str)
            .filter(|c| matches!(*c, "KR" | "US"))
            .ok_or_else(|| "toss_holding_invalid_market_country".to_owned())?;
        if country != expected_country {
            other_market.insert(symbol.to_owned());
            continue;
        }
        let currency = match row.get("currency") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if is_clean_text(s) => Some(s.clone()),
            Some(_) => return Err("toss_holding_invalid_currency".to_owned()),
        };
        let key: HoldingIdentity = (symbol.to_owned(), country.to_owned(), currency);
        let bucket = seen.entry(key).or_default();
        if bucket.iter().any(|prev| prev == row) {
            continue;
        }
        bucket.push(row.clone());
        if !groups.contains_key(symbol) {
            symbol_order.push(symbol.to_owned());
        }
        groups
            .entry(symbol.to_owned())
            .or_default()
            .push(row.clone());
    }

    if symbol_order.iter().any(|sym| other_market.contains(sym)) {
        return Err("toss_holdings_symbol_in_both_markets".to_owned());
    }
    let mut ordered = Vec::with_capacity(symbol_order.len());
    for sym in symbol_order {
        if let Some(rows) = groups.remove(&sym) {
            ordered.push((sym, rows));
        }
    }
    Ok(ordered)
}

/// Validates one per-symbol `sellableQuantity` response against `rows` and allocates sellable
/// quantities sequentially across rows so `sum(allocated) == sellable <= sum(row quantities)`.
pub(crate) fn allocate_toss_sellable(
    market: Market,
    rows: &[Map<String, Value>],
    sellable_val: &Value,
    observed_at: UtcInstant,
) -> Result<(Decimal, Vec<TossPositionSnapshot>), String> {
    let raw_sellable = sellable_val
        .as_object()
        .and_then(|obj| obj.get("sellableQuantity"))
        .and_then(Value::as_str)
        .ok_or_else(|| "toss_missing_sellable_quantity".to_owned())?;
    let sellable_total = parse_market_non_negative_qty(market, raw_sellable, "sellable_quantity")?;

    let mut quantities = Vec::with_capacity(rows.len());
    let mut sum_qty = Decimal::ZERO;
    for row in rows {
        let raw_qty = row
            .get("quantity")
            .and_then(Value::as_str)
            .ok_or_else(|| "toss_holding_missing_quantity".to_owned())?;
        let qty = parse_market_non_negative_qty(market, raw_qty, "holding_quantity")?;
        sum_qty = sum_qty
            .checked_add(qty)
            .ok_or_else(|| "toss_holding_quantity_overflow".to_owned())?;
        quantities.push(qty);
    }
    if sellable_total > sum_qty {
        return Err("toss_sellable_exceeds_holding".to_owned());
    }

    let mut remaining = sellable_total;
    let mut positions = Vec::with_capacity(rows.len());
    for (row, exact_qty) in rows.iter().zip(quantities.into_iter()) {
        let part = exact_qty.min(remaining);
        remaining = remaining
            .checked_sub(part)
            .ok_or_else(|| "toss_sellable_underflow".to_owned())?;
        positions.push(build_position_snapshot(
            market,
            row,
            exact_qty,
            part,
            observed_at,
        )?);
    }
    Ok((sellable_total, positions))
}

fn build_position_snapshot(
    market: Market,
    row: &Map<String, Value>,
    exact_qty: Decimal,
    exact_sellable: Decimal,
    observed_at: UtcInstant,
) -> Result<TossPositionSnapshot, String> {
    let symbol = row
        .get("symbol")
        .and_then(Value::as_str)
        .filter(|s| is_clean_text(s))
        .ok_or_else(|| "toss_holding_missing_symbol".to_owned())?;
    let name = row
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && !s.bytes().any(|b| b < 0x20 || b == 0x7f))
        .ok_or_else(|| "toss_holding_missing_name".to_owned())?;
    let default_ccy = market_currency_str(market).map_err(|_| "unsupported_market".to_owned())?;
    let ccy_str = match row.get("currency") {
        Some(Value::String(s)) if is_clean_text(s) => s.as_str(),
        None | Some(Value::Null) => default_ccy,
        Some(_) => return Err("toss_holding_invalid_currency".to_owned()),
    };
    let currency =
        Currency::new(ccy_str).map_err(|_| "toss_holding_invalid_currency".to_owned())?;
    let avg_dec = parse_non_negative_str(row.get("averagePurchasePrice"), "average_price")?;
    let last_dec = parse_non_negative_str(row.get("lastPrice"), "last_price")?;
    let mv_raw = row
        .get("marketValue")
        .and_then(Value::as_object)
        .and_then(|mv| mv.get("amount"));
    let mv_dec = parse_non_negative_str(mv_raw, "market_value")?;

    let is_us = market == Market::Us;
    let whole_qty = floor_non_negative_u64(exact_qty, "holding_quantity")?;
    let whole_sellable = floor_non_negative_u64(exact_sellable, "sellable_quantity")?;
    Ok(TossPositionSnapshot {
        provider: Venue::Toss,
        symbol: symbol.to_owned(),
        name: name.to_owned(),
        market,
        currency: currency.clone(),
        quantity: whole_qty,
        sellable: whole_sellable,
        quantity_exact: is_us.then_some(exact_qty),
        sellable_exact: is_us.then_some(exact_sellable),
        average_price: Price::parse(&format_toss_decimal(avg_dec), currency.clone())
            .map_err(|_| "toss_holding_invalid_average_price".to_owned())?,
        last_price: Price::parse(&format_toss_decimal(last_dec), currency.clone())
            .map_err(|_| "toss_holding_invalid_last_price".to_owned())?,
        market_value: Money::parse(&format_toss_decimal(mv_dec), currency)
            .map_err(|_| "toss_holding_invalid_market_value".to_owned())?,
        observed_at,
    })
}

fn parse_non_negative_str(raw: Option<&Value>, label: &str) -> Result<Decimal, String> {
    let text = raw
        .and_then(Value::as_str)
        .ok_or_else(|| format!("toss_holding_missing_{label}"))?;
    let dec = parse_strict_decimal(text).ok_or_else(|| format!("toss_holding_invalid_{label}"))?;
    if dec < Decimal::ZERO {
        return Err(format!("toss_holding_negative_{label}"));
    }
    Ok(dec)
}
