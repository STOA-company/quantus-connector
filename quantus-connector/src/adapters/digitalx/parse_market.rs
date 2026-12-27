//! Exact-Decimal parsers for DigitalX public quotation endpoints.
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::digitalx::{
        parse::{
            parse_id_string, parse_opt_dec_or_zero, parse_val_decimal, parse_val_i64, required_str,
            row_symbol_matches,
        },
        types::{
            DigitalXBookLevel, DigitalXCandle, DigitalXMarketPair, DigitalXOrderBook,
            DigitalXPublicTrade, DigitalXTickTier, DigitalXTicker,
        },
    },
    order::OrderSide,
};

pub(crate) fn parse_currency_pairs(data: &Value) -> Result<Vec<DigitalXMarketPair>, String> {
    let arr = data
        .as_array()
        .ok_or_else(|| "digitalx_currency_pairs_not_array".to_owned())?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| "digitalx_currency_pair_not_object".to_owned())?;
        let base = required_str(obj, "baseCurrency", "digitalx_missing_base_currency")?
            .to_ascii_uppercase();
        let quote = required_str(obj, "quoteCurrency", "digitalx_missing_quote_currency")?
            .to_ascii_uppercase();
        let native = required_str(obj, "symbol", "digitalx_missing_pair_symbol")?.to_owned();
        let active = obj.get("status").and_then(Value::as_str) == Some("launched");
        out.push(DigitalXMarketPair {
            symbol: format!("{base}/{quote}"),
            native,
            base,
            quote,
            active,
            min_order_value: parse_val_decimal(obj.get("minOrderValue")),
            max_order_value: parse_val_decimal(obj.get("maxOrderValue")),
        });
    }
    Ok(out)
}

pub(crate) fn parse_tick_size_policy(
    native_symbol: &str,
    data: &Value,
) -> Result<Vec<DigitalXTickTier>, String> {
    let entries = data
        .as_array()
        .ok_or_else(|| "digitalx_tick_policy_malformed".to_owned())?;
    let mut matched: Option<&Map<String, Value>> = None;
    for entry in entries {
        let obj = entry
            .as_object()
            .ok_or_else(|| "digitalx_tick_policy_row_not_object".to_owned())?;
        if obj.get("symbol").and_then(Value::as_str) == Some(native_symbol) {
            if matched.is_some() {
                return Err("digitalx_tick_policy_duplicate_symbol".to_owned());
            }
            matched = Some(obj);
        }
    }
    let symbol_row = matched.ok_or_else(|| "digitalx_tick_policy_symbol_not_found".to_owned())?;
    let rows = symbol_row
        .get("tickSizePolicy")
        .and_then(Value::as_array)
        .ok_or_else(|| "digitalx_missing_tick_policy_array".to_owned())?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let obj = row
            .as_object()
            .ok_or_else(|| "digitalx_tick_tier_not_object".to_owned())?;
        let price_from = parse_val_decimal(obj.get("priceGte"))
            .filter(|d| *d >= Decimal::ZERO)
            .ok_or_else(|| "digitalx_invalid_tick_price_gte".to_owned())?;
        let tick_size = parse_val_decimal(obj.get("tickSize"))
            .filter(|d| *d > Decimal::ZERO)
            .ok_or_else(|| "digitalx_invalid_tick_size".to_owned())?;
        out.push(DigitalXTickTier {
            price_from,
            price_to: None,
            tick_size,
        });
    }
    if out.is_empty() {
        return Err("digitalx_empty_tick_policy".to_owned());
    }
    Ok(out)
}

pub(crate) fn parse_ticker(symbol: &str, data: &Value) -> Result<DigitalXTicker, String> {
    let obj = data
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(Value::as_object)
        .ok_or_else(|| "digitalx_ticker_missing_row".to_owned())?;
    if !row_symbol_matches(obj, symbol) {
        return Err("digitalx_ticker_symbol_mismatch".to_owned());
    }
    let optional = |key: &str| parse_opt_dec_or_zero(obj.get(key), "digitalx_ticker_invalid_field");
    Ok(DigitalXTicker {
        symbol: symbol.to_owned(),
        close: parse_val_decimal(obj.get("close"))
            .filter(|d| *d > Decimal::ZERO)
            .ok_or_else(|| "digitalx_ticker_invalid_close".to_owned())?,
        best_bid: optional("bestBidPrice")?,
        best_ask: optional("bestAskPrice")?,
        high: optional("high")?,
        low: optional("low")?,
        volume: optional("volume")?,
        quote_volume: optional("quoteVolume")?,
        last_traded_at_ms: parse_val_i64(obj.get("lastTradedAt")).unwrap_or(0),
    })
}

pub(crate) fn parse_order_book(symbol: &str, data: &Value) -> Result<DigitalXOrderBook, String> {
    let obj = data
        .as_object()
        .ok_or_else(|| "digitalx_orderbook_not_object".to_owned())?;
    Ok(DigitalXOrderBook {
        symbol: symbol.to_owned(),
        bids: parse_book_side(obj.get("bids"))?,
        asks: parse_book_side(obj.get("asks"))?,
        timestamp_ms: parse_val_i64(obj.get("timestamp")).unwrap_or(0),
    })
}

fn parse_book_side(raw: Option<&Value>) -> Result<Vec<DigitalXBookLevel>, String> {
    let arr = raw
        .and_then(Value::as_array)
        .ok_or_else(|| "digitalx_book_missing_side".to_owned())?;
    let mut levels = Vec::with_capacity(arr.len());
    for entry in arr {
        let obj: &Map<String, Value> = entry
            .as_object()
            .ok_or_else(|| "digitalx_book_level_not_object".to_owned())?;
        levels.push(DigitalXBookLevel {
            price: parse_val_decimal(obj.get("price"))
                .filter(|d| *d > Decimal::ZERO)
                .ok_or_else(|| "digitalx_book_invalid_price".to_owned())?,
            qty: parse_val_decimal(obj.get("qty"))
                .filter(|d| *d >= Decimal::ZERO)
                .ok_or_else(|| "digitalx_book_invalid_qty".to_owned())?,
        });
    }
    Ok(levels)
}

pub(crate) fn parse_public_trades(
    symbol: &str,
    data: &Value,
) -> Result<Vec<DigitalXPublicTrade>, String> {
    let arr = data
        .as_array()
        .ok_or_else(|| "digitalx_trades_not_array".to_owned())?;
    let mut out = Vec::with_capacity(arr.len());
    for row in arr {
        let obj = row
            .as_object()
            .ok_or_else(|| "digitalx_trade_not_object".to_owned())?;
        let buyer_taker = obj
            .get("isBuyerTaker")
            .and_then(Value::as_bool)
            .ok_or_else(|| "digitalx_trade_missing_taker_flag".to_owned())?;
        out.push(DigitalXPublicTrade {
            id: parse_id_string(obj.get("tradeId"))
                .ok_or_else(|| "digitalx_trade_missing_id".to_owned())?,
            symbol: symbol.to_owned(),
            side: if buyer_taker {
                OrderSide::Buy
            } else {
                OrderSide::Sell
            },
            price: parse_val_decimal(obj.get("price"))
                .ok_or_else(|| "digitalx_trade_invalid_price".to_owned())?,
            qty: parse_val_decimal(obj.get("qty"))
                .ok_or_else(|| "digitalx_trade_invalid_qty".to_owned())?,
            timestamp_ms: parse_val_i64(obj.get("timestamp")).unwrap_or(0),
        });
    }
    Ok(out)
}

pub(crate) fn parse_candles(data: &Value) -> Result<Vec<DigitalXCandle>, String> {
    let arr = data
        .as_array()
        .ok_or_else(|| "digitalx_candles_not_array".to_owned())?;
    let mut out = Vec::with_capacity(arr.len());
    for row in arr {
        let obj = row
            .as_object()
            .ok_or_else(|| "digitalx_candle_not_object".to_owned())?;
        out.push(DigitalXCandle {
            timestamp_ms: parse_val_i64(obj.get("timestamp"))
                .ok_or_else(|| "digitalx_candle_invalid_ts".to_owned())?,
            open: parse_val_decimal(obj.get("open"))
                .ok_or_else(|| "digitalx_candle_invalid_open".to_owned())?,
            high: parse_val_decimal(obj.get("high"))
                .ok_or_else(|| "digitalx_candle_invalid_high".to_owned())?,
            low: parse_val_decimal(obj.get("low"))
                .ok_or_else(|| "digitalx_candle_invalid_low".to_owned())?,
            close: parse_val_decimal(obj.get("close"))
                .ok_or_else(|| "digitalx_candle_invalid_close".to_owned())?,
            volume: parse_val_decimal(obj.get("volume"))
                .ok_or_else(|| "digitalx_candle_invalid_volume".to_owned())?,
        });
    }
    Ok(out)
}
