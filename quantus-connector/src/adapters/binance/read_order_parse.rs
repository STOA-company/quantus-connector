//! Strict parsers for Binance order status and open orders snapshots.
use std::collections::BTreeMap;

use qb_types::{time::UtcInstant, Money, Observed};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::binance::{
        errors::sanitize_binance_token,
        read_parse_helpers::{
            decimal_to_qty, optional_non_empty_str, parse_id_value, parse_optional_bool,
            parse_optional_non_negative_decimal, parse_optional_non_negative_i64,
            parse_optional_position_side, parse_optional_positive_decimal,
            parse_optional_positive_price, parse_order_side, parse_required_decimal,
        },
        read_types::{BinanceExchangeOrderState, BinanceOrderLookup, BinanceOrderStatusSnapshot},
        types::{format_plain_decimal, from_native_symbol, ParsedBinanceSymbol},
    },
    core::Product,
    order::OrderType,
};

pub(crate) fn parse_order_status_row(
    product: Product,
    payload: &Value,
    lookup: &BinanceOrderLookup,
    parsed: &ParsedBinanceSymbol,
    observed_at: UtcInstant,
) -> Observed<BinanceOrderStatusSnapshot> {
    let snap = match parse_single_order_row(product, payload, observed_at) {
        Ok(snap) => snap,
        Err(reason) => return Observed::Unknown { reason },
    };
    if snap.native_symbol != parsed.native || snap.symbol != parsed.canonical {
        return Observed::Unknown {
            reason: "binance_order_symbol_mismatch".to_owned(),
        };
    }
    if lookup
        .order_id
        .as_deref()
        .is_some_and(|expected| snap.order_id != expected)
    {
        return Observed::Unknown {
            reason: "binance_order_id_mismatch".to_owned(),
        };
    }
    if lookup
        .orig_client_order_id
        .as_deref()
        .is_some_and(|expected| snap.client_order_id.as_deref() != Some(expected))
    {
        return Observed::Unknown {
            reason: "binance_order_client_id_mismatch".to_owned(),
        };
    }
    Observed::Known(snap)
}

pub(crate) fn parse_open_orders_array(
    payload: &Value,
    product: Product,
    expected_native: Option<&str>,
    observed_at: UtcInstant,
) -> Observed<Vec<BinanceOrderStatusSnapshot>> {
    match parse_open_orders_inner(payload, product, expected_native, observed_at) {
        Ok(orders) => Observed::Known(orders),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_open_orders_inner(
    payload: &Value,
    product: Product,
    expected_native: Option<&str>,
    observed_at: UtcInstant,
) -> Result<Vec<BinanceOrderStatusSnapshot>, String> {
    let rows = payload
        .as_array()
        .ok_or_else(|| "binance_open_orders_expected_array".to_owned())?;
    let mut seen: BTreeMap<String, BinanceOrderStatusSnapshot> = BTreeMap::new();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let snap = parse_single_order_row(product, row, observed_at)?;
        if expected_native.is_some_and(|native| snap.native_symbol != native) {
            return Err("binance_open_orders_symbol_mismatch".to_owned());
        }
        if let Some(existing) = seen.get(&snap.order_id) {
            if existing.client_order_id != snap.client_order_id
                || existing.symbol != snap.symbol
                || existing.state != snap.state
                || existing.orig_qty != snap.orig_qty
                || existing.executed_qty != snap.executed_qty
            {
                return Err("binance_open_orders_conflicting_duplicate".to_owned());
            }
        } else {
            seen.insert(snap.order_id.clone(), snap.clone());
            out.push(snap);
        }
    }
    Ok(out)
}

pub(crate) fn parse_single_order_row(
    product: Product,
    row: &Value,
    observed_at: UtcInstant,
) -> Result<BinanceOrderStatusSnapshot, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "binance_order_row_not_object".to_owned())?;
    let order_id = parse_id_value(obj.get("orderId"), "binance_order_missing_order_id")?;
    let client_order_id =
        optional_non_empty_str(obj.get("clientOrderId"), "binance_order_invalid_client_id")?;
    let native = obj
        .get("symbol")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "binance_order_missing_symbol".to_owned())?;
    let (canonical, quote_ccy) = from_native_symbol(product, native)
        .ok_or_else(|| "binance_order_invalid_symbol".to_owned())?;
    let side = parse_order_side(obj.get("side"))?;
    let order_type = parse_order_type(obj.get("type"))?;
    let state = parse_order_state(obj.get("status"))?;
    let orig_dec = parse_required_decimal(obj, "origQty", "binance_order_invalid_orig_qty")?;
    if orig_dec < Decimal::ZERO {
        return Err("binance_order_negative_orig_qty".to_owned());
    }
    let exec_dec =
        parse_required_decimal(obj, "executedQty", "binance_order_invalid_executed_qty")?;
    if exec_dec < Decimal::ZERO {
        return Err("binance_order_negative_executed_qty".to_owned());
    }
    if orig_dec > Decimal::ZERO && exec_dec > orig_dec {
        return Err("binance_order_executed_exceeds_orig".to_owned());
    }
    let orig_quote_order_qty =
        parse_optional_positive_decimal(obj.get("origQuoteOrderQty"), "orig_quote_order_qty")?
            .map(|dec| {
                Money::parse(&format_plain_decimal(dec), quote_ccy.clone())
                    .map_err(|_| "binance_order_invalid_orig_quote_order_qty".to_owned())
            })
            .transpose()?;
    let cum_quote_raw = obj
        .get("cummulativeQuoteQty")
        .or_else(|| obj.get("cumQuote"));
    let cumulative_quote_qty =
        parse_optional_non_negative_decimal(cum_quote_raw, "cumulative_quote_qty")?
            .map(|dec| {
                Money::parse(&format_plain_decimal(dec), quote_ccy.clone())
                    .map_err(|_| "binance_order_invalid_cumulative_quote_qty".to_owned())
            })
            .transpose()?;
    Ok(BinanceOrderStatusSnapshot {
        order_id,
        client_order_id,
        symbol: canonical,
        native_symbol: native.to_owned(),
        side,
        order_type,
        state,
        orig_qty: decimal_to_qty(orig_dec, "orig_qty")?,
        executed_qty: decimal_to_qty(exec_dec, "executed_qty")?,
        orig_quote_order_qty,
        cumulative_quote_qty,
        price: parse_optional_positive_price(obj.get("price"), &quote_ccy, "price")?,
        avg_price: parse_optional_positive_price(obj.get("avgPrice"), &quote_ccy, "avg_price")?,
        reduce_only: parse_optional_bool(obj.get("reduceOnly"))?,
        position_side: parse_optional_position_side(obj.get("positionSide"))?,
        time_ms: parse_order_timestamp_ms(obj)?,
        observed_at,
    })
}

fn parse_order_type(raw: Option<&Value>) -> Result<OrderType, String> {
    match raw.and_then(Value::as_str) {
        Some("LIMIT" | "LIMIT_MAKER") => Ok(OrderType::Limit),
        Some("MARKET") => Ok(OrderType::Market),
        _ => Err("binance_order_invalid_order_type".to_owned()),
    }
}

fn parse_order_state(raw: Option<&Value>) -> Result<BinanceExchangeOrderState, String> {
    match raw.and_then(Value::as_str) {
        Some("NEW") => Ok(BinanceExchangeOrderState::New),
        Some("PARTIALLY_FILLED") => Ok(BinanceExchangeOrderState::PartiallyFilled),
        Some("FILLED") => Ok(BinanceExchangeOrderState::Filled),
        Some("CANCELED" | "CANCELLED") => Ok(BinanceExchangeOrderState::Canceled),
        Some("PENDING_CANCEL") => Ok(BinanceExchangeOrderState::PendingCancel),
        Some("REJECTED") => Ok(BinanceExchangeOrderState::Rejected),
        Some("EXPIRED") => Ok(BinanceExchangeOrderState::Expired),
        Some("EXPIRED_IN_MATCH") => Ok(BinanceExchangeOrderState::ExpiredInMatch),
        Some(other) => Err(format!(
            "binance_unknown_order_status_{}",
            sanitize_binance_token(other)
        )),
        None => Err("binance_order_missing_status".to_owned()),
    }
}

fn parse_order_timestamp_ms(obj: &Map<String, Value>) -> Result<i64, String> {
    let raw = obj
        .get("updateTime")
        .or_else(|| obj.get("transactTime"))
        .or_else(|| obj.get("time"));
    parse_optional_non_negative_i64(raw, "order_time")
}
