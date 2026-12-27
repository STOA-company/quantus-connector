//! Strict exact-Decimal parsers for Bitget V2/V3 orders, fills, and conditional TP/SL rows.
use std::collections::BTreeMap;

use qb_types::{time::UtcInstant, Currency, Money, Observed, Qty};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::bitget::{
        errors::BitgetEnvelope,
        read_parse::{
            first_data_object, parse_non_negative_decimal_or_zero, parse_optional_i64,
            parse_optional_money, parse_optional_positive_price, required_non_empty,
        },
        types::{
            bitget_format_plain_decimal, from_native_symbol, BitgetExchangeOrderState,
            BitgetMarginMode, BitgetOrderLookup, BitgetOrderStatusSnapshot, BitgetOrderUnit,
            ParsedBitgetSymbol,
        },
    },
    core::{is_safe_identifier, Product},
    order::{OrderSide, OrderType},
};

pub(crate) fn parse_order_status_v2(
    env: &BitgetEnvelope,
    product: Product,
    demo: bool,
    lookup: &BitgetOrderLookup,
    parsed: &ParsedBitgetSymbol,
    observed_at: UtcInstant,
) -> Observed<BitgetOrderStatusSnapshot> {
    let Some(obj) = first_data_object(&env.data) else {
        return Observed::Unknown {
            reason: "bitget_order_not_found_empty_data".to_owned(),
        };
    };
    let snap = match parse_order_row(obj, product, demo, Some(parsed), false, observed_at) {
        Ok(s) => s,
        Err(reason) => return Observed::Unknown { reason },
    };
    verify_lookup_match(snap, lookup, parsed)
}

pub(crate) fn parse_order_status_v3(
    env: &BitgetEnvelope,
    product: Product,
    lookup: &BitgetOrderLookup,
    parsed: &ParsedBitgetSymbol,
    observed_at: UtcInstant,
) -> Observed<BitgetOrderStatusSnapshot> {
    let Some(obj) = first_data_object(&env.data) else {
        return Observed::Unknown {
            reason: "bitget_order_not_found_empty_data".to_owned(),
        };
    };
    if let Err(reason) = verify_uta_category(obj, product, true) {
        return Observed::Unknown { reason };
    }
    let snap = match parse_order_row(obj, product, false, Some(parsed), true, observed_at) {
        Ok(s) => s,
        Err(reason) => return Observed::Unknown { reason },
    };
    verify_lookup_match(snap, lookup, parsed)
}

fn verify_lookup_match(
    snap: BitgetOrderStatusSnapshot,
    lookup: &BitgetOrderLookup,
    parsed: &ParsedBitgetSymbol,
) -> Observed<BitgetOrderStatusSnapshot> {
    if snap.native_symbol != parsed.native || snap.symbol != parsed.canonical {
        return Observed::Unknown {
            reason: "bitget_order_symbol_mismatch".to_owned(),
        };
    }
    if lookup
        .order_id
        .as_deref()
        .is_some_and(|expected| snap.order_id != expected)
    {
        return Observed::Unknown {
            reason: "bitget_order_id_mismatch".to_owned(),
        };
    }
    if lookup
        .client_oid
        .as_deref()
        .is_some_and(|expected| snap.client_oid.as_deref() != Some(expected))
    {
        return Observed::Unknown {
            reason: "bitget_order_client_oid_mismatch".to_owned(),
        };
    }
    Observed::Known(snap)
}

pub(crate) fn parse_open_orders_v2(
    env: &BitgetEnvelope,
    product: Product,
    demo: bool,
    expected_native: Option<&str>,
    observed_at: UtcInstant,
) -> Observed<Vec<BitgetOrderStatusSnapshot>> {
    let rows = match product {
        Product::Spot => env.data.as_array(),
        Product::Linear => match &env.data {
            Value::Null => return Observed::Known(Vec::new()),
            Value::Bool(_)
            | Value::Number(_)
            | Value::String(_)
            | Value::Array(_)
            | Value::Object(_) => first_data_object(&env.data)
                .and_then(|obj| obj.get("entrustedList"))
                .and_then(Value::as_array),
        },
        Product::Future | Product::Option => None,
    };
    let Some(items) = rows else {
        return Observed::Unknown {
            reason: "bitget_open_orders_missing_list".to_owned(),
        };
    };
    parse_open_order_rows(items, product, demo, false, expected_native, observed_at)
}

pub(crate) fn parse_open_orders_v3(
    env: &BitgetEnvelope,
    product: Product,
    expected_native: Option<&str>,
    observed_at: UtcInstant,
) -> Observed<Vec<BitgetOrderStatusSnapshot>> {
    let Some(items) = first_data_object(&env.data)
        .and_then(|obj| obj.get("list"))
        .and_then(Value::as_array)
    else {
        return Observed::Unknown {
            reason: "bitget_uta_open_orders_missing_list".to_owned(),
        };
    };
    parse_open_order_rows(items, product, false, true, expected_native, observed_at)
}

fn parse_open_order_rows(
    rows: &[Value],
    product: Product,
    demo: bool,
    is_v3: bool,
    expected_native: Option<&str>,
    observed_at: UtcInstant,
) -> Observed<Vec<BitgetOrderStatusSnapshot>> {
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(obj) = row.as_object() else {
            return Observed::Unknown {
                reason: "bitget_order_row_non_object".to_owned(),
            };
        };
        if is_v3 {
            if let Err(reason) = verify_uta_category(obj, product, false) {
                return Observed::Unknown { reason };
            }
        }
        let snap = match parse_order_row(obj, product, demo, None, is_v3, observed_at) {
            Ok(s) => s,
            Err(reason) => return Observed::Unknown { reason },
        };
        if expected_native.is_some_and(|native| snap.native_symbol != native) {
            return Observed::Unknown {
                reason: "bitget_open_orders_symbol_mismatch".to_owned(),
            };
        }
        out.push(snap);
    }
    Observed::Known(out)
}

fn parse_order_row(
    obj: &Map<String, Value>,
    product: Product,
    demo: bool,
    fallback_symbol: Option<&ParsedBitgetSymbol>,
    is_v3: bool,
    observed_at: UtcInstant,
) -> Result<BitgetOrderStatusSnapshot, String> {
    let order_id = required_non_empty(obj, "orderId", "bitget_order_missing_id")?;
    if !is_safe_identifier(&order_id) {
        return Err("bitget_order_invalid_id".to_owned());
    }
    let client_oid = obj
        .get("clientOid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let (native_symbol, symbol, quote_ccy) =
        resolve_row_symbol(obj, product, demo, fallback_symbol)?;
    let side = parse_side(obj.get("side"))?;
    let order_type = parse_order_type(obj.get("orderType"))?;
    let state = parse_order_state(obj, is_v3)?;
    let unit = BitgetOrderUnit::for_order(product, order_type, side);
    let req_val = select_requested_value(obj, unit, is_v3);
    let requested_dec = parse_non_negative_decimal_or_zero(req_val)
        .map_err(|()| "bitget_order_invalid_size".to_owned())?;
    let filled_key = if is_v3 { "cumExecQty" } else { "baseVolume" };
    let filled_dec = parse_non_negative_decimal_or_zero(obj.get(filled_key))
        .map_err(|()| "bitget_order_invalid_filled_qty".to_owned())?;
    let (requested_base_qty, requested_quote_amount, remaining_base_qty) =
        build_order_quantities(unit, state, requested_dec, filled_dec, &quote_ccy)?;
    let filled_base_qty = Qty::parse(&bitget_format_plain_decimal(filled_dec))
        .map_err(|_| "bitget_order_invalid_filled_qty".to_owned())?;
    let quote_key = if is_v3 { "cumExecValue" } else { "quoteVolume" };
    let quote_volume = parse_optional_money(obj.get(quote_key), &quote_ccy)?;
    let price = parse_optional_positive_price(obj.get("price"), &quote_ccy)?;
    let avg_key = if is_v3 { "avgPrice" } else { "priceAvg" };
    let avg_price = parse_optional_positive_price(obj.get(avg_key), &quote_ccy)?;
    let reduce_only = parse_reduce_only(obj.get("reduceOnly"));
    let margin_mode = obj
        .get("marginMode")
        .and_then(Value::as_str)
        .and_then(BitgetMarginMode::parse_wire);
    let ts_key = if is_v3 { "createdTime" } else { "cTime" };
    let created_at_ms = parse_optional_i64(obj.get(ts_key)).unwrap_or(0);
    Ok(BitgetOrderStatusSnapshot {
        order_id,
        client_oid,
        symbol,
        native_symbol,
        side,
        order_type,
        unit,
        state,
        requested_base_qty,
        requested_quote_amount,
        filled_base_qty,
        remaining_base_qty,
        quote_volume,
        price,
        avg_price,
        reduce_only,
        margin_mode,
        created_at_ms,
        observed_at,
    })
}

fn select_requested_value(
    obj: &Map<String, Value>,
    unit: BitgetOrderUnit,
    is_v3: bool,
) -> Option<&Value> {
    if is_v3 {
        if unit == BitgetOrderUnit::QuoteCoin {
            return obj
                .get("amount")
                .filter(|v| !matches!(v, Value::Null) && v.as_str() != Some(""))
                .or_else(|| obj.get("qty"));
        }
        return obj.get("qty");
    }
    obj.get("size")
}

type OrderQuantities = (Option<Qty>, Option<Money>, Option<Qty>);

fn build_order_quantities(
    unit: BitgetOrderUnit,
    state: BitgetExchangeOrderState,
    requested_dec: Decimal,
    filled_dec: Decimal,
    quote_ccy: &Currency,
) -> Result<OrderQuantities, String> {
    let zero_qty = Qty::parse("0").map_err(|_| "bitget_order_invalid_qty".to_owned())?;
    match unit {
        BitgetOrderUnit::QuoteCoin => {
            let quote_money = Money::parse(
                &bitget_format_plain_decimal(requested_dec),
                quote_ccy.clone(),
            )
            .map_err(|_| "bitget_order_invalid_quote_amount".to_owned())?;
            let remaining = state.is_terminal().then_some(zero_qty);
            Ok((None, Some(quote_money), remaining))
        }
        BitgetOrderUnit::BaseCoin => {
            if !requested_dec.is_zero() && filled_dec > requested_dec {
                return Err("bitget_order_filled_exceeds_size".to_owned());
            }
            let base_qty = Qty::parse(&bitget_format_plain_decimal(requested_dec))
                .map_err(|_| "bitget_order_invalid_size".to_owned())?;
            let rem_dec = if state.is_terminal() {
                Decimal::ZERO
            } else {
                requested_dec
                    .checked_sub(filled_dec)
                    .map_or(Decimal::ZERO, |diff| diff.max(Decimal::ZERO))
            };
            let remaining = Qty::parse(&bitget_format_plain_decimal(rem_dec))
                .map_err(|_| "bitget_order_invalid_remaining".to_owned())?;
            Ok((Some(base_qty), None, Some(remaining)))
        }
    }
}

fn resolve_row_symbol(
    obj: &Map<String, Value>,
    product: Product,
    demo: bool,
    fallback: Option<&ParsedBitgetSymbol>,
) -> Result<(String, String, Currency), String> {
    match obj
        .get("symbol")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        Some(native) => {
            if let Some(fb) = fallback {
                if fb.native == native {
                    let ccy = Currency::new(&fb.quote)
                        .map_err(|_| "bitget_order_invalid_currency".to_owned())?;
                    return Ok((fb.native.clone(), fb.canonical.clone(), ccy));
                }
            }
            let (canonical, ccy) = from_native_symbol(product, demo, native)
                .ok_or_else(|| "bitget_order_invalid_symbol".to_owned())?;
            Ok((native.to_owned(), canonical, ccy))
        }
        None => {
            let fb = fallback.ok_or_else(|| "bitget_order_missing_symbol".to_owned())?;
            let ccy =
                Currency::new(&fb.quote).map_err(|_| "bitget_order_invalid_currency".to_owned())?;
            Ok((fb.native.clone(), fb.canonical.clone(), ccy))
        }
    }
}

pub(crate) fn parse_side(raw: Option<&Value>) -> Result<OrderSide, String> {
    match raw
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("buy") => Ok(OrderSide::Buy),
        Some("sell") => Ok(OrderSide::Sell),
        _ => Err("bitget_order_invalid_side".to_owned()),
    }
}

fn parse_order_type(raw: Option<&Value>) -> Result<OrderType, String> {
    match raw
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("limit") => Ok(OrderType::Limit),
        Some("market") => Ok(OrderType::Market),
        _ => Err("bitget_order_invalid_type".to_owned()),
    }
}

fn parse_order_state(
    obj: &Map<String, Value>,
    is_v3: bool,
) -> Result<BitgetExchangeOrderState, String> {
    let raw = if is_v3 {
        obj.get("orderStatus")
    } else {
        // Mix detail uses `state`, orders-pending uses `status`.
        obj.get("status").or_else(|| obj.get("state"))
    };
    match raw
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("live" | "new" | "init") => Ok(BitgetExchangeOrderState::Live),
        Some("partially_filled") => Ok(BitgetExchangeOrderState::PartiallyFilled),
        Some("filled") => Ok(BitgetExchangeOrderState::Filled),
        Some("cancelled" | "canceled") => Ok(BitgetExchangeOrderState::Cancelled),
        Some("rejected") => Ok(BitgetExchangeOrderState::Rejected),
        _ => Err("bitget_order_unknown_status".to_owned()),
    }
}

fn parse_reduce_only(raw: Option<&Value>) -> bool {
    match raw {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s.eq_ignore_ascii_case("yes") || s.eq_ignore_ascii_case("true"),
        Some(Value::Null | Value::Number(_) | Value::Array(_) | Value::Object(_)) | None => false,
    }
}

pub(crate) fn dedup_open_orders(
    items: Vec<BitgetOrderStatusSnapshot>,
) -> Result<Vec<BitgetOrderStatusSnapshot>, String> {
    let mut seen: BTreeMap<String, BitgetOrderStatusSnapshot> = BTreeMap::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Some(existing) = seen.get(&item.order_id) {
            let matches = existing.client_oid == item.client_oid
                && existing.symbol == item.symbol
                && existing.state == item.state
                && existing.requested_base_qty == item.requested_base_qty
                && existing.requested_quote_amount == item.requested_quote_amount
                && existing.filled_base_qty == item.filled_base_qty;
            if !matches {
                return Err("bitget_open_orders_conflicting_duplicate".to_owned());
            }
        } else {
            seen.insert(item.order_id.clone(), item.clone());
            out.push(item);
        }
    }
    Ok(out)
}

pub(crate) use crate::adapters::bitget::read_trade_parse::{
    parse_algo_orders_page, parse_my_trades_v2_page, parse_my_trades_v3_page, verify_uta_category,
};
