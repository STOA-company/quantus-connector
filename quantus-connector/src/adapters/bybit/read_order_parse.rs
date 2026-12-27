//! Strict parsers for Bybit V5 order status, open orders, and `/v5/execution/list` fills.
use std::collections::BTreeMap;

use qb_types::{time::UtcInstant, Money, Observed, Price, Qty};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::bybit::{
        errors::{sanitize_bybit_code, BybitEnvelope},
        read_parse::{
            extract_next_page_cursor, parse_optional_non_negative_decimal,
            parse_optional_non_negative_i64, parse_optional_positive_price, verify_category,
        },
        types::{
            from_native_symbol, product_category, BybitExchangeOrderState, BybitMarketUnit,
            BybitOrderLookup, BybitOrderStatusSnapshot, ParsedBybitSymbol,
        },
    },
    core::{is_safe_identifier, parse_strict_decimal, Product},
    order::{OrderSide, OrderType},
    page::Page,
    reconcile::RecordedFill,
};

pub(crate) struct ParsedBybitFill {
    pub(crate) order_id: String,
    pub(crate) order_link_id: Option<String>,
    pub(crate) native_symbol: String,
    pub(crate) fill: RecordedFill,
}

pub(crate) fn parse_order_status_row(
    product: Product,
    row: &Value,
    lookup: &BybitOrderLookup,
    parsed_symbol: &ParsedBybitSymbol,
    observed_at: UtcInstant,
) -> Observed<BybitOrderStatusSnapshot> {
    let snapshot = match parse_order_row(product, row, observed_at) {
        Ok(snap) => snap,
        Err(reason) => return Observed::Unknown { reason },
    };
    if snapshot.native_symbol != parsed_symbol.native || snapshot.symbol != parsed_symbol.canonical
    {
        return Observed::Unknown {
            reason: "bybit_order_symbol_mismatch".to_owned(),
        };
    }
    if lookup
        .order_id
        .as_deref()
        .is_some_and(|expected_id| snapshot.order_id != expected_id)
    {
        return Observed::Unknown {
            reason: "bybit_order_id_mismatch".to_owned(),
        };
    }
    if lookup
        .order_link_id
        .as_deref()
        .is_some_and(|expected_link| snapshot.order_link_id.as_deref() != Some(expected_link))
    {
        return Observed::Unknown {
            reason: "bybit_order_link_id_mismatch".to_owned(),
        };
    }
    Observed::Known(snapshot)
}

pub(crate) fn parse_open_orders_page(
    env: &BybitEnvelope,
    product: Product,
    expected_native: Option<&str>,
    observed_at: UtcInstant,
) -> Observed<Page<BybitOrderStatusSnapshot>> {
    if let Err(reason) = verify_product(env, product) {
        return Observed::Unknown { reason };
    }
    let Some(rows) = env.result.get("list").and_then(Value::as_array) else {
        return Observed::Unknown {
            reason: "bybit_open_orders_missing_list".to_owned(),
        };
    };
    let next_cursor = match extract_next_page_cursor(&env.result) {
        Ok(cursor) => cursor,
        Err(reason) => return Observed::Unknown { reason },
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let snap = match parse_order_row(product, row, observed_at) {
            Ok(snap) => snap,
            Err(reason) => return Observed::Unknown { reason },
        };
        if expected_native.is_some_and(|native| snap.native_symbol != native) {
            return Observed::Unknown {
                reason: "bybit_open_orders_symbol_mismatch".to_owned(),
            };
        }
        items.push(snap);
    }
    Observed::Known(Page {
        items,
        end: next_cursor.is_none(),
        next_cursor,
        observed_at,
    })
}

pub(crate) fn verify_product(env: &BybitEnvelope, product: Product) -> Result<(), String> {
    let category = product_category(product).map_err(|err| err.to_string())?;
    verify_category(env, category)
}

pub(crate) fn dedup_open_orders(
    items: Vec<BybitOrderStatusSnapshot>,
) -> Result<Vec<BybitOrderStatusSnapshot>, String> {
    let mut seen: BTreeMap<String, BybitOrderStatusSnapshot> = BTreeMap::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Some(existing) = seen.get(&item.order_id) {
            let matches = existing.order_link_id == item.order_link_id
                && existing.symbol == item.symbol
                && existing.state == item.state
                && existing.qty == item.qty
                && existing.cum_exec_qty == item.cum_exec_qty;
            if !matches {
                return Err("bybit_open_orders_conflicting_duplicate".to_owned());
            }
        } else {
            seen.insert(item.order_id.clone(), item.clone());
            out.push(item);
        }
    }
    Ok(out)
}

pub(crate) fn parse_executions_page(
    env: &BybitEnvelope,
    product: Product,
    observed_at: UtcInstant,
) -> Observed<Page<ParsedBybitFill>> {
    if let Err(reason) = verify_product(env, product) {
        return Observed::Unknown { reason };
    }
    let Some(rows) = env.result.get("list").and_then(Value::as_array) else {
        return Observed::Unknown {
            reason: "bybit_executions_missing_list".to_owned(),
        };
    };
    let next_cursor = match extract_next_page_cursor(&env.result) {
        Ok(cursor) => cursor,
        Err(reason) => return Observed::Unknown { reason },
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        match parse_execution_row(product, row) {
            Ok(fill) => items.push(fill),
            Err(reason) => return Observed::Unknown { reason },
        }
    }
    Observed::Known(Page {
        items,
        end: next_cursor.is_none(),
        next_cursor,
        observed_at,
    })
}

fn parse_order_row(
    product: Product,
    row: &Value,
    observed_at: UtcInstant,
) -> Result<BybitOrderStatusSnapshot, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "bybit_order_row_not_object".to_owned())?;
    let order_id = required_safe_str(obj, "orderId", "bybit_order_missing_order_id")?;
    let order_link_id = optional_clean_str(obj.get("orderLinkId"), "bybit_order_invalid_link_id")?;
    let native = obj
        .get("symbol")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "bybit_order_missing_symbol".to_owned())?;
    let (canonical, quote_ccy) = from_native_symbol(product, native)
        .ok_or_else(|| "bybit_order_invalid_symbol".to_owned())?;
    let side = parse_order_side(obj.get("side"))?;
    let order_type = parse_order_type(obj.get("orderType"))?;
    let market_unit = parse_optional_market_unit(obj.get("marketUnit"))?;
    let state = parse_order_state(obj.get("orderStatus"))?;
    let qty_dec = parse_required_decimal(obj, "qty", "bybit_order_invalid_qty")?;
    if qty_dec <= Decimal::ZERO {
        return Err("bybit_order_non_positive_qty".to_owned());
    }
    let cum_exec_dec =
        parse_required_decimal(obj, "cumExecQty", "bybit_order_invalid_cum_exec_qty")?;
    if cum_exec_dec < Decimal::ZERO {
        return Err("bybit_order_negative_cum_exec_qty".to_owned());
    }
    if cum_exec_dec > qty_dec {
        return Err("bybit_order_cum_exec_exceeds_qty".to_owned());
    }
    let cum_exec_value =
        parse_optional_non_negative_decimal(obj.get("cumExecValue"), "cum_exec_value")?
            .map(|dec| {
                Money::parse(&dec.normalize().to_string(), quote_ccy.clone())
                    .map_err(|_| "bybit_order_invalid_cum_exec_value".to_owned())
            })
            .transpose()?;
    Ok(BybitOrderStatusSnapshot {
        order_id,
        order_link_id,
        symbol: canonical,
        native_symbol: native.to_owned(),
        side,
        order_type,
        market_unit,
        state,
        qty: decimal_to_qty(qty_dec, "qty")?,
        cum_exec_qty: decimal_to_qty(cum_exec_dec, "cum_exec_qty")?,
        cum_exec_value,
        price: parse_optional_positive_price(obj.get("price"), &quote_ccy, "price")?,
        avg_price: parse_optional_positive_price(obj.get("avgPrice"), &quote_ccy, "avg_price")?,
        reduce_only: parse_optional_bool(obj.get("reduceOnly"))?,
        created_at_ms: parse_optional_non_negative_i64(obj.get("createdTime"), "created_time")?,
        observed_at,
    })
}

fn parse_execution_row(product: Product, row: &Value) -> Result<ParsedBybitFill, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "bybit_exec_row_not_object".to_owned())?;
    let exec_id = required_safe_str(obj, "execId", "bybit_exec_missing_exec_id")?;
    let order_id = required_safe_str(obj, "orderId", "bybit_exec_missing_order_id")?;
    let order_link_id = optional_clean_str(obj.get("orderLinkId"), "bybit_exec_invalid_link_id")?;
    let native = obj
        .get("symbol")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "bybit_exec_missing_symbol".to_owned())?;
    let (_canonical, quote_ccy) = from_native_symbol(product, native)
        .ok_or_else(|| "bybit_exec_invalid_symbol".to_owned())?;
    let exec_qty = parse_required_decimal(obj, "execQty", "bybit_exec_invalid_qty")?;
    if exec_qty <= Decimal::ZERO {
        return Err("bybit_exec_non_positive_qty".to_owned());
    }
    let exec_price = parse_required_decimal(obj, "execPrice", "bybit_exec_invalid_price")?;
    if exec_price <= Decimal::ZERO {
        return Err("bybit_exec_non_positive_price".to_owned());
    }
    let exec_time_ms = parse_required_exec_time_ms(obj.get("execTime"))?;
    let sequence = u64::try_from(exec_time_ms).map_err(|_| "bybit_exec_invalid_time".to_owned())?;
    let price = Price::parse(&exec_price.normalize().to_string(), quote_ccy)
        .map_err(|_| "bybit_exec_invalid_price".to_owned())?;
    Ok(ParsedBybitFill {
        order_id,
        order_link_id,
        native_symbol: native.to_owned(),
        fill: RecordedFill {
            execution_id: exec_id,
            qty: decimal_to_qty(exec_qty, "exec_qty")?,
            price,
            sequence,
            occurred_at_unix_secs: exec_time_ms.div_euclid(1_000),
        },
    })
}

fn parse_order_side(raw: Option<&Value>) -> Result<OrderSide, String> {
    match raw.and_then(Value::as_str) {
        Some("Buy") => Ok(OrderSide::Buy),
        Some("Sell") => Ok(OrderSide::Sell),
        _ => Err("bybit_order_invalid_side".to_owned()),
    }
}

fn parse_order_type(raw: Option<&Value>) -> Result<OrderType, String> {
    match raw.and_then(Value::as_str) {
        Some("Limit") => Ok(OrderType::Limit),
        Some("Market") => Ok(OrderType::Market),
        _ => Err("bybit_order_invalid_order_type".to_owned()),
    }
}

fn parse_optional_market_unit(raw: Option<&Value>) -> Result<Option<BybitMarketUnit>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) if s == "baseCoin" => Ok(Some(BybitMarketUnit::BaseCoin)),
        Some(Value::String(s)) if s == "quoteCoin" => Ok(Some(BybitMarketUnit::QuoteCoin)),
        Some(_) => Err("bybit_order_invalid_market_unit".to_owned()),
    }
}

fn parse_order_state(raw: Option<&Value>) -> Result<BybitExchangeOrderState, String> {
    match raw.and_then(Value::as_str) {
        Some("New") => Ok(BybitExchangeOrderState::New),
        Some("PartiallyFilled") => Ok(BybitExchangeOrderState::PartiallyFilled),
        Some("Untriggered") => Ok(BybitExchangeOrderState::Untriggered),
        Some("Filled") => Ok(BybitExchangeOrderState::Filled),
        Some("Cancelled" | "Canceled") => Ok(BybitExchangeOrderState::Cancelled),
        Some("PartiallyFilledCanceled" | "PartiallyFilledCancelled") => {
            Ok(BybitExchangeOrderState::PartiallyFilledCanceled)
        }
        Some("Rejected") => Ok(BybitExchangeOrderState::Rejected),
        Some("Deactivated") => Ok(BybitExchangeOrderState::Deactivated),
        Some(other) => Err(format!(
            "bybit_unknown_order_status_{}",
            sanitize_bybit_code(other)
        )),
        None => Err("bybit_order_missing_status".to_owned()),
    }
}

fn parse_optional_bool(raw: Option<&Value>) -> Result<bool, String> {
    match raw {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(v)) => Ok(*v),
        Some(Value::String(s)) if s == "true" => Ok(true),
        Some(Value::String(s)) if s == "false" || s.is_empty() => Ok(false),
        Some(_) => Err("bybit_order_invalid_reduce_only".to_owned()),
    }
}

fn parse_required_exec_time_ms(raw: Option<&Value>) -> Result<i64, String> {
    match raw {
        Some(Value::String(s)) if !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) => s
            .parse::<i64>()
            .map_err(|_| "bybit_exec_invalid_time".to_owned()),
        Some(Value::Number(n)) => n
            .as_i64()
            .filter(|v| *v >= 0)
            .ok_or_else(|| "bybit_exec_invalid_time".to_owned()),
        _ => Err("bybit_exec_invalid_time".to_owned()),
    }
}

fn parse_required_decimal(
    obj: &Map<String, Value>,
    field: &str,
    err: &str,
) -> Result<Decimal, String> {
    obj.get(field)
        .and_then(Value::as_str)
        .and_then(parse_strict_decimal)
        .ok_or_else(|| err.to_owned())
}

fn required_safe_str(obj: &Map<String, Value>, field: &str, err: &str) -> Result<String, String> {
    obj.get(field)
        .and_then(Value::as_str)
        .filter(|val| is_safe_identifier(val))
        .map(str::to_owned)
        .ok_or_else(|| err.to_owned())
}

fn optional_clean_str(raw: Option<&Value>, err: &str) -> Result<Option<String>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(err.to_owned()),
    }
}

fn decimal_to_qty(value: Decimal, label: &str) -> Result<Qty, String> {
    Qty::parse(&value.normalize().to_string()).map_err(|_| format!("bybit_invalid_{label}"))
}
