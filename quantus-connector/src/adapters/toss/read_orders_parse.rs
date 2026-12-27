//! Strict parser for Toss Securities `/api/v1/orders` responses (rejecting `hasNext == true`).
use std::collections::BTreeSet;

use qb_types::{time::UtcInstant, Observed};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::toss::types::{
        parse_market_non_negative_qty, parse_toss_order_status, TossOrderRecord, TossOrderSnapshot,
    },
    core::{is_clean_text, is_safe_identifier, parse_strict_decimal, Market, Venue},
    order::OrderSide,
};

pub(crate) fn parse_toss_orders_page(
    val: &Value,
    market: Market,
    symbol_filter: Option<&str>,
    observed_at: UtcInstant,
) -> Observed<Vec<TossOrderRecord>> {
    match parse_toss_orders_inner(val, market, symbol_filter, observed_at) {
        Ok(rows) => Observed::Known(rows),
        Err(reason) => Observed::Unknown { reason },
    }
}

/// Refuses an open-order list that repeats an order id or accounts for more than the ordered quantity.
pub(crate) fn verify_open_order_rows(rows: &[TossOrderSnapshot]) -> Result<(), String> {
    let mut seen = BTreeSet::new();
    for row in rows {
        if !seen.insert(row.order_id.as_str()) {
            return Err("toss_open_orders_duplicate_order_id".to_owned());
        }
        let Some(quantity) = row.quantity else {
            continue;
        };
        let accounted = row
            .filled
            .checked_add(row.cancelled.unwrap_or_default())
            .and_then(|sum| sum.checked_add(row.remaining.unwrap_or_default()))
            .ok_or_else(|| "toss_open_orders_quantity_overflow".to_owned())?;
        if accounted > quantity {
            return Err("toss_open_orders_quantity_exceeded".to_owned());
        }
    }
    Ok(())
}

fn parse_toss_orders_inner(
    val: &Value,
    market: Market,
    symbol_filter: Option<&str>,
    observed_at: UtcInstant,
) -> Result<Vec<TossOrderRecord>, String> {
    let obj = val
        .as_object()
        .ok_or_else(|| "toss_orders_not_object".to_owned())?;
    match obj.get("hasNext") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => {}
        Some(Value::Bool(true)) => return Err("toss_orders_pagination_unverified".to_owned()),
        Some(Value::Number(_) | Value::String(_) | Value::Array(_) | Value::Object(_)) => {
            return Err("toss_orders_invalid_has_next".to_owned());
        }
    }
    let orders = obj
        .get("orders")
        .and_then(Value::as_array)
        .ok_or_else(|| "toss_orders_missing_array".to_owned())?;
    let mut parsed = Vec::with_capacity(orders.len());
    for item in orders {
        let row = item
            .as_object()
            .ok_or_else(|| "toss_order_row_not_object".to_owned())?;
        let symbol = row
            .get("symbol")
            .and_then(Value::as_str)
            .filter(|s| is_clean_text(s))
            .ok_or_else(|| "toss_order_missing_symbol".to_owned())?;
        if let Some(filter) = symbol_filter {
            if symbol != filter {
                continue;
            }
        }
        parsed.push(parse_single_order_row(row, symbol, market, observed_at)?);
    }
    Ok(parsed)
}

fn parse_single_order_row(
    row: &Map<String, Value>,
    symbol: &str,
    market: Market,
    observed_at: UtcInstant,
) -> Result<TossOrderRecord, String> {
    let order_id = row
        .get("orderId")
        .and_then(Value::as_str)
        .filter(|id| is_safe_identifier(id))
        .ok_or_else(|| "toss_order_missing_order_id".to_owned())?;
    let client_order_id = match row.get("clientOrderId") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if is_clean_text(s) => Some(s.clone()),
        Some(
            Value::Bool(_)
            | Value::Number(_)
            | Value::String(_)
            | Value::Array(_)
            | Value::Object(_),
        ) => return Err("toss_order_invalid_client_order_id".to_owned()),
    };
    let order_amount = parse_optional_positive_decimal(row.get("orderAmount"), "order_amount")?;
    let quantity = match row.get("quantity") {
        Some(Value::String(text)) => {
            let dec = parse_market_non_negative_qty(market, text, "order_quantity")?;
            if dec <= Decimal::ZERO {
                return Err("toss_order_non_positive_quantity".to_owned());
            }
            Some(dec)
        }
        None | Some(Value::Null) if order_amount.is_some() => None,
        None
        | Some(
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_),
        ) => return Err("toss_order_missing_quantity".to_owned()),
    };
    let exec = row
        .get("execution")
        .and_then(Value::as_object)
        .ok_or_else(|| "toss_order_missing_execution".to_owned())?;
    let filled_str = exec
        .get("filledQuantity")
        .and_then(Value::as_str)
        .ok_or_else(|| "toss_order_missing_filled_quantity".to_owned())?;
    let filled = parse_market_non_negative_qty(market, filled_str, "filled_quantity")?;
    let cancelled = parse_optional_market_qty(
        exec.get("cancelledQuantity")
            .or_else(|| row.get("cancelledQuantity")),
        market,
        "cancelled_quantity",
    )?;
    let remaining = parse_optional_market_qty(
        exec.get("remainingQuantity")
            .or_else(|| row.get("remainingQuantity")),
        market,
        "remaining_quantity",
    )?;
    let status_str = row
        .get("status")
        .and_then(Value::as_str)
        .ok_or_else(|| "toss_order_missing_status".to_owned())?;
    let side = parse_optional_side(row.get("side"))?;
    Ok(TossOrderRecord {
        snapshot: TossOrderSnapshot {
            provider: Venue::Toss,
            order_id: order_id.to_owned(),
            client_order_id,
            symbol: symbol.to_owned(),
            market,
            quantity,
            order_amount,
            filled,
            cancelled,
            remaining,
            status: parse_toss_order_status(status_str),
            observed_at,
        },
        side,
    })
}

fn parse_optional_side(raw: Option<&Value>) -> Result<Option<OrderSide>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.eq_ignore_ascii_case("BUY") => Ok(Some(OrderSide::Buy)),
        Some(Value::String(text)) if text.eq_ignore_ascii_case("SELL") => Ok(Some(OrderSide::Sell)),
        Some(
            Value::Bool(_)
            | Value::Number(_)
            | Value::String(_)
            | Value::Array(_)
            | Value::Object(_),
        ) => Err("toss_order_invalid_side".to_owned()),
    }
}

fn parse_optional_positive_decimal(
    raw: Option<&Value>,
    label: &str,
) -> Result<Option<Decimal>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let dec = parse_strict_decimal(text).ok_or_else(|| format!("toss_invalid_{label}"))?;
            if dec <= Decimal::ZERO {
                return Err(format!("toss_non_positive_{label}"));
            }
            Ok(Some(dec))
        }
        Some(Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
            Err(format!("toss_invalid_{label}"))
        }
    }
}

fn parse_optional_market_qty(
    raw: Option<&Value>,
    market: Market,
    label: &str,
) -> Result<Option<Decimal>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(parse_market_non_negative_qty(market, text, label)?)),
        Some(Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
            Err(format!("toss_invalid_{label}"))
        }
    }
}
