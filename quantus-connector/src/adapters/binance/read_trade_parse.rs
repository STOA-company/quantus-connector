//! Strict parsers for Binance `/api/v3/myTrades`, `/fapi/v1/userTrades`, and `/fapi/v1/openAlgoOrders`.
use qb_types::{time::UtcInstant, Currency, Money, Observed, Price};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::binance::{
        errors::sanitize_binance_token,
        read_parse_helpers::{
            decimal_to_qty, optional_non_empty_str, parse_id_value, parse_optional_bool,
            parse_optional_non_negative_decimal, parse_order_side, parse_required_decimal,
            parse_required_positive_i64,
        },
        read_types::{BinanceAlgoExitKind, BinanceAlgoOrderSnapshot, BinanceTradeFill},
        types::{format_plain_decimal, ParsedBinanceSymbol},
    },
    core::Product,
    order::OrderSide,
};

pub(crate) fn parse_my_trades_array(
    payload: &Value,
    product: Product,
    parsed: &ParsedBinanceSymbol,
    expected_order_id: Option<&str>,
) -> Observed<Vec<BinanceTradeFill>> {
    match parse_my_trades_inner(payload, product, parsed, expected_order_id) {
        Ok(trades) => Observed::Known(trades),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_my_trades_inner(
    payload: &Value,
    product: Product,
    parsed: &ParsedBinanceSymbol,
    expected_order_id: Option<&str>,
) -> Result<Vec<BinanceTradeFill>, String> {
    let rows = payload
        .as_array()
        .ok_or_else(|| "binance_trades_expected_array".to_owned())?;
    let quote_ccy =
        Currency::new(&parsed.quote).map_err(|_| "binance_trades_invalid_currency".to_owned())?;
    let mut fills = Vec::with_capacity(rows.len());
    for row in rows {
        let fill = parse_single_trade_row(row, product, parsed, &quote_ccy)?;
        if expected_order_id.is_some_and(|expected| fill.order_id != expected) {
            return Err("binance_trade_order_id_mismatch".to_owned());
        }
        fills.push(fill);
    }
    Ok(fills)
}

fn parse_single_trade_row(
    row: &Value,
    product: Product,
    parsed: &ParsedBinanceSymbol,
    quote_ccy: &Currency,
) -> Result<BinanceTradeFill, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "binance_trade_row_not_object".to_owned())?;
    let trade_id = parse_id_value(obj.get("id"), "binance_trade_missing_id")?;
    let order_id = parse_id_value(obj.get("orderId"), "binance_trade_missing_order_id")?;
    if let Some(sym) = obj.get("symbol").and_then(Value::as_str) {
        if sym != parsed.native {
            return Err("binance_trade_symbol_mismatch".to_owned());
        }
    }
    let side = parse_trade_side(obj, product)?;
    let price_dec = parse_required_decimal(obj, "price", "binance_trade_invalid_price")?;
    if price_dec <= Decimal::ZERO {
        return Err("binance_trade_non_positive_price".to_owned());
    }
    let qty_dec = parse_required_decimal(obj, "qty", "binance_trade_invalid_qty")?;
    if qty_dec <= Decimal::ZERO {
        return Err("binance_trade_non_positive_qty".to_owned());
    }
    let time_ms = parse_required_positive_i64(obj.get("time"))
        .ok_or_else(|| "binance_trade_invalid_time".to_owned())?;
    let commission = parse_optional_trade_commission(obj)?;
    let price = Price::parse(&format_plain_decimal(price_dec), quote_ccy.clone())
        .map_err(|_| "binance_trade_invalid_price".to_owned())?;
    Ok(BinanceTradeFill {
        trade_id,
        order_id,
        symbol: parsed.canonical.clone(),
        native_symbol: parsed.native.clone(),
        side,
        price,
        qty: decimal_to_qty(qty_dec, "trade_qty")?,
        commission,
        time_ms,
    })
}

fn parse_trade_side(obj: &Map<String, Value>, product: Product) -> Result<OrderSide, String> {
    if let Some(side_val) = obj.get("side") {
        return parse_order_side(Some(side_val));
    }
    if product == Product::Spot {
        if let Some(is_buyer) = obj.get("isBuyer").and_then(Value::as_bool) {
            return Ok(if is_buyer {
                OrderSide::Buy
            } else {
                OrderSide::Sell
            });
        }
    }
    Err("binance_trade_missing_side".to_owned())
}

fn parse_optional_trade_commission(obj: &Map<String, Value>) -> Result<Option<Money>, String> {
    let Some(comm_dec) = parse_optional_non_negative_decimal(obj.get("commission"), "commission")?
    else {
        return Ok(None);
    };
    let asset = obj
        .get("commissionAsset")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "binance_trade_missing_commission_asset".to_owned())?;
    let ccy =
        Currency::new(asset).map_err(|_| "binance_trade_invalid_commission_asset".to_owned())?;
    let money = Money::parse(&format_plain_decimal(comm_dec), ccy)
        .map_err(|_| "binance_trade_invalid_commission".to_owned())?;
    Ok(Some(money))
}

pub(crate) fn parse_open_algo_orders_array(
    payload: &Value,
    parsed: &ParsedBinanceSymbol,
    observed_at: UtcInstant,
) -> Observed<Vec<BinanceAlgoOrderSnapshot>> {
    match parse_open_algo_inner(payload, parsed, observed_at) {
        Ok(rows) => Observed::Known(rows),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_open_algo_inner(
    payload: &Value,
    parsed: &ParsedBinanceSymbol,
    observed_at: UtcInstant,
) -> Result<Vec<BinanceAlgoOrderSnapshot>, String> {
    let rows = payload
        .as_array()
        .ok_or_else(|| "binance_algo_orders_expected_array".to_owned())?;
    let quote_ccy =
        Currency::new(&parsed.quote).map_err(|_| "binance_algo_invalid_currency".to_owned())?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(snap) = parse_single_algo_row(row, parsed, &quote_ccy, observed_at)? {
            out.push(snap);
        }
    }
    Ok(out)
}

fn parse_single_algo_row(
    row: &Value,
    parsed: &ParsedBinanceSymbol,
    quote_ccy: &Currency,
    observed_at: UtcInstant,
) -> Result<Option<BinanceAlgoOrderSnapshot>, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "binance_algo_row_not_object".to_owned())?;
    if let Some(sym) = obj.get("symbol").and_then(Value::as_str) {
        if sym != parsed.native {
            return Err("binance_algo_symbol_mismatch".to_owned());
        }
    }
    let kind_str = obj
        .get("orderType")
        .or_else(|| obj.get("type"))
        .and_then(Value::as_str);
    let exit_kind = match kind_str {
        Some("STOP_MARKET") => BinanceAlgoExitKind::StopMarket,
        Some("TAKE_PROFIT_MARKET") => BinanceAlgoExitKind::TakeProfitMarket,
        _ => return Ok(None),
    };
    let algo_id = parse_id_value(obj.get("algoId"), "binance_algo_missing_id")?;
    let client_algo_id =
        optional_non_empty_str(obj.get("clientAlgoId"), "binance_algo_invalid_client_id")?;
    let qty_dec = parse_required_decimal(obj, "quantity", "binance_algo_invalid_quantity")?;
    if qty_dec <= Decimal::ZERO {
        return Err("binance_algo_non_positive_quantity".to_owned());
    }
    let trigger_dec =
        parse_required_decimal(obj, "triggerPrice", "binance_algo_invalid_trigger_price")?;
    if trigger_dec <= Decimal::ZERO {
        return Err("binance_algo_non_positive_trigger_price".to_owned());
    }
    let side = match obj.get("side") {
        None | Some(Value::Null) => None,
        Some(v) => Some(parse_order_side(Some(v))?),
    };
    let algo_status = obj
        .get("algoStatus")
        .and_then(Value::as_str)
        .map(sanitize_binance_token)
        .unwrap_or_else(|| "NEW".to_owned());
    Ok(Some(BinanceAlgoOrderSnapshot {
        algo_id,
        client_algo_id,
        symbol: parsed.canonical.clone(),
        native_symbol: parsed.native.clone(),
        exit_kind,
        side,
        quantity: decimal_to_qty(qty_dec, "algo_quantity")?,
        trigger_price: Price::parse(&format_plain_decimal(trigger_dec), quote_ccy.clone())
            .map_err(|_| "binance_algo_invalid_trigger_price".to_owned())?,
        reduce_only: parse_optional_bool(obj.get("reduceOnly"))?,
        algo_status,
        observed_at,
    }))
}
