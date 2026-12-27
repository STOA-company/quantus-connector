//! Exact-Decimal parsers for DigitalX private balance, order, and trade payloads.
use std::collections::BTreeSet;

use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::digitalx::types::{
        digitalx_from_native_symbol, DigitalXBalanceEntry, DigitalXMyTrade, DigitalXOrderSnapshot,
        DigitalXOrderStatus, DigitalXOrderType,
    },
    core::parse_strict_decimal,
    order::OrderSide,
};

pub(crate) fn parse_val_decimal(val: Option<&Value>) -> Option<Decimal> {
    match val {
        Some(Value::String(s)) => parse_strict_decimal(s.trim()),
        Some(Value::Number(n)) => parse_strict_decimal(&n.to_string()),
        Some(Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_)) | None => None,
    }
}

pub(crate) fn parse_val_i64(val: Option<&Value>) -> Option<i64> {
    match val {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        Some(Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_)) | None => None,
    }
}

pub(crate) fn parse_id_string(val: Option<&Value>) -> Option<String> {
    match val {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(
            Value::String(_) | Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_),
        )
        | None => None,
    }
}

pub(crate) fn required_str<'a>(
    obj: &'a Map<String, Value>,
    key: &str,
    err: &str,
) -> Result<&'a str, String> {
    obj.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| err.to_owned())
}

fn parse_side(raw: Option<&str>) -> Option<OrderSide> {
    match raw?.to_ascii_lowercase().as_str() {
        "buy" => Some(OrderSide::Buy),
        "sell" => Some(OrderSide::Sell),
        _ => None,
    }
}

fn parse_order_type(raw: Option<&str>) -> Option<DigitalXOrderType> {
    match raw?.to_ascii_lowercase().as_str() {
        "limit" => Some(DigitalXOrderType::Limit),
        "market" => Some(DigitalXOrderType::Market),
        "best" => Some(DigitalXOrderType::Best),
        _ => None,
    }
}

fn parse_raw_status(raw: &str) -> DigitalXOrderStatus {
    match raw {
        "pending" => DigitalXOrderStatus::Pending,
        "open" => DigitalXOrderStatus::Open,
        "partiallyFilled" => DigitalXOrderStatus::PartiallyFilled,
        "filled" => DigitalXOrderStatus::Filled,
        "canceled" => DigitalXOrderStatus::Canceled,
        "partiallyFilledCanceled" => DigitalXOrderStatus::PartiallyFilledCanceled,
        "expired" => DigitalXOrderStatus::Expired,
        _ => DigitalXOrderStatus::Unknown,
    }
}

pub(crate) fn parse_balances(data: &Value) -> Result<Vec<DigitalXBalanceEntry>, String> {
    let arr = data
        .as_array()
        .ok_or_else(|| "digitalx_balance_not_array".to_owned())?;
    let mut out = Vec::with_capacity(arr.len());
    let mut seen = BTreeSet::new();
    for row in arr {
        let obj = row
            .as_object()
            .ok_or_else(|| "digitalx_balance_row_not_object".to_owned())?;
        let asset = required_str(obj, "currency", "digitalx_balance_missing_currency")?
            .to_ascii_uppercase();
        if !seen.insert(asset.clone()) {
            return Err("digitalx_balance_duplicate_currency".to_owned());
        }
        let available = parse_val_decimal(obj.get("available"))
            .ok_or_else(|| "digitalx_balance_invalid_available".to_owned())?;
        let trade_in_use = parse_val_decimal(obj.get("tradeInUse"))
            .ok_or_else(|| "digitalx_balance_invalid_trade_in_use".to_owned())?;
        let withdrawal_in_use = parse_val_decimal(obj.get("withdrawalInUse"))
            .ok_or_else(|| "digitalx_balance_invalid_withdrawal_in_use".to_owned())?;
        if [available, trade_in_use, withdrawal_in_use]
            .iter()
            .any(|v| *v < Decimal::ZERO)
        {
            return Err("digitalx_balance_negative".to_owned());
        }
        let locked = trade_in_use
            .checked_add(withdrawal_in_use)
            .ok_or_else(|| "digitalx_balance_locked_overflow".to_owned())?;
        out.push(DigitalXBalanceEntry {
            asset,
            available,
            trade_in_use,
            withdrawal_in_use,
            locked,
        });
    }
    Ok(out)
}

/// Parses a DigitalX order object using unit-matched normalization.
pub(crate) fn parse_order_obj(
    symbol: &str,
    obj: &Map<String, Value>,
) -> Result<DigitalXOrderSnapshot, String> {
    if !row_symbol_matches(obj, symbol) {
        return Err("digitalx_order_symbol_mismatch".to_owned());
    }
    let order_id = parse_id_string(obj.get("orderId"))
        .ok_or_else(|| "digitalx_order_missing_id".to_owned())?;
    let side = parse_side(obj.get("side").and_then(Value::as_str));
    let order_type = parse_order_type(obj.get("orderType").and_then(Value::as_str));
    let quote_buy = side == Some(OrderSide::Buy)
        && matches!(
            order_type,
            Some(DigitalXOrderType::Market | DigitalXOrderType::Best)
        );
    let amount_base = if quote_buy {
        None
    } else {
        Some(
            parse_opt_dec(obj.get("qty"), "digitalx_order_invalid_qty")?
                .filter(|qty| *qty > Decimal::ZERO)
                .ok_or_else(|| "digitalx_order_invalid_qty".to_owned())?,
        )
    };
    let amount_quote = if quote_buy {
        parse_opt_dec(obj.get("amt"), "digitalx_order_invalid_amt")?
    } else {
        None
    };
    let cost_quote = parse_opt_dec(obj.get("filledAmt"), "digitalx_order_invalid_filled_amt")?;
    let price = parse_opt_dec(obj.get("price"), "digitalx_order_invalid_price")?;
    let raw_status = obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let wire_status = parse_raw_status(&raw_status);
    let filled_base = parse_filled_base(obj, wire_status)?;
    let status = normalize_order_status(
        wire_status,
        quote_buy,
        amount_base,
        amount_quote,
        filled_base,
        cost_quote,
    );
    let remaining_base = compute_remaining(status, amount_base, filled_base);
    let client_order_id = obj
        .get("clientOrderId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok(DigitalXOrderSnapshot {
        order_id,
        client_order_id,
        symbol: symbol.to_owned(),
        side,
        order_type,
        amount_base,
        amount_quote,
        cost_quote,
        price,
        filled_base,
        remaining_base,
        status,
        raw_status,
        created_at_ms: parse_val_i64(obj.get("createdAt")).unwrap_or(0),
    })
}

/// Missing fills mean zero only for an order that has not started filling. On a finished order
/// they would otherwise turn an executed order into a full cancellation.
fn parse_filled_base(
    obj: &Map<String, Value>,
    status: DigitalXOrderStatus,
) -> Result<Decimal, String> {
    match parse_opt_dec(obj.get("filledQty"), "digitalx_order_invalid_filled")? {
        Some(filled) if filled < Decimal::ZERO => Err("digitalx_order_invalid_filled".to_owned()),
        Some(filled) => Ok(filled),
        None if matches!(
            status,
            DigitalXOrderStatus::Pending | DigitalXOrderStatus::Open
        ) =>
        {
            Ok(Decimal::ZERO)
        }
        None => Err("digitalx_order_missing_filled".to_owned()),
    }
}

/// `true` when the row names no symbol, or names exactly the requested canonical one.
pub(crate) fn row_symbol_matches(obj: &Map<String, Value>, symbol: &str) -> bool {
    obj.get("symbol").is_none_or(|raw| {
        raw.as_str()
            .and_then(|native| digitalx_from_native_symbol(native).ok())
            .is_some_and(|canonical| canonical.eq_ignore_ascii_case(symbol))
    })
}

fn normalize_order_status(
    status: DigitalXOrderStatus,
    quote_buy: bool,
    amount_base: Option<Decimal>,
    amount_quote: Option<Decimal>,
    filled_base: Decimal,
    cost_quote: Option<Decimal>,
) -> DigitalXOrderStatus {
    if status != DigitalXOrderStatus::Filled {
        return status;
    }
    let (target, executed) = if quote_buy {
        (amount_quote, cost_quote)
    } else {
        (amount_base, Some(filled_base))
    };
    if let (Some(tgt), Some(exec)) = (target, executed) {
        if exec < tgt {
            return if filled_base > Decimal::ZERO {
                DigitalXOrderStatus::PartiallyFilledCanceled
            } else {
                DigitalXOrderStatus::Canceled
            };
        }
    }
    status
}

fn compute_remaining(
    status: DigitalXOrderStatus,
    amount_base: Option<Decimal>,
    filled_base: Decimal,
) -> Option<Decimal> {
    if status.is_terminal() {
        Some(Decimal::ZERO)
    } else {
        amount_base.map(|amt| {
            amt.checked_sub(filled_base)
                .unwrap_or(Decimal::ZERO)
                .max(Decimal::ZERO)
        })
    }
}

pub(crate) fn parse_opt_dec_or_zero(val: Option<&Value>, err: &str) -> Result<Decimal, String> {
    Ok(parse_opt_dec(val, err)?.unwrap_or(Decimal::ZERO))
}

fn parse_opt_dec(val: Option<&Value>, err: &str) -> Result<Option<Decimal>, String> {
    match val {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(v) => parse_val_decimal(Some(v))
            .map(Some)
            .ok_or_else(|| err.to_owned()),
    }
}

pub(crate) fn parse_my_trades(symbol: &str, data: &Value) -> Result<Vec<DigitalXMyTrade>, String> {
    let arr = data
        .as_array()
        .ok_or_else(|| "digitalx_my_trades_not_array".to_owned())?;
    let mut out = Vec::with_capacity(arr.len());
    for row in arr {
        let obj = row
            .as_object()
            .ok_or_else(|| "digitalx_my_trade_not_object".to_owned())?;
        if !row_symbol_matches(obj, symbol) {
            return Err("digitalx_my_trade_symbol_mismatch".to_owned());
        }
        let fee_qty = parse_opt_dec_or_zero(obj.get("feeQty"), "digitalx_my_trade_invalid_fee")?;
        out.push(DigitalXMyTrade {
            trade_id: parse_id_string(obj.get("tradeId"))
                .ok_or_else(|| "digitalx_my_trade_missing_id".to_owned())?,
            order_id: parse_id_string(obj.get("orderId"))
                .ok_or_else(|| "digitalx_my_trade_missing_order_id".to_owned())?,
            symbol: symbol.to_owned(),
            side: parse_side(obj.get("side").and_then(Value::as_str)),
            price: parse_val_decimal(obj.get("price"))
                .ok_or_else(|| "digitalx_my_trade_invalid_price".to_owned())?,
            qty: parse_val_decimal(obj.get("qty"))
                .ok_or_else(|| "digitalx_my_trade_invalid_qty".to_owned())?,
            fee_qty,
            fee_currency: obj
                .get("feeCurrency")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            traded_at_ms: parse_val_i64(obj.get("tradedAt"))
                .ok_or_else(|| "digitalx_my_trade_missing_traded_at".to_owned())?,
        });
    }
    Ok(out)
}
