//! Shared KRW-v1 parsers for Upbit and Bithumb responses.
mod orders;

pub(crate) use orders::parse_v1_order;

use std::collections::BTreeSet;

use qb_types::{time::UtcInstant, Currency, Money, Price};
use rust_decimal::Decimal;

use crate::{
    adapters::krw_common::{
        auth::parse_iso_to_unix_ms, idempotency::parse_krw_v1_native_symbol, json::KrwJson,
        tick::KrwMarket, KrwBalanceSnapshot, KrwCandle, KrwOrderBook, KrwOrderBookEntry,
        KrwPublicTrade, KrwQuote, KrwVenue,
    },
    core::{AssetBalance, AvailableBalanceSemantics, Market, Product},
    order::OrderSide,
};

/// Parses a single `/v1/market/all` row. Listed markets are always `active = true` even when a
/// warning flag (`market_event.warning` on Upbit, `market_warning` on Bithumb) is set.
pub(crate) fn parse_v1_market(venue: KrwVenue, row: &KrwJson) -> Result<KrwMarket, String> {
    let native = row
        .get("market")
        .and_then(KrwJson::as_str)
        .ok_or_else(|| "missing_market_code".to_owned())?;
    let parsed = parse_krw_v1_native_symbol(native)?;
    let upbit_warn = row
        .get("market_event")
        .and_then(|ev| ev.get("warning"))
        .and_then(KrwJson::as_bool)
        .unwrap_or(false);
    let bithumb_warn = row
        .get("market_warning")
        .and_then(KrwJson::as_str)
        .is_some_and(|w| w.eq_ignore_ascii_case("CAUTION"));
    Ok(KrwMarket {
        venue,
        symbol: parsed.canonical,
        native: native.to_owned(),
        base: parsed.base,
        quote: parsed.quote,
        active: true,
        warning: upbit_warn || bithumb_warn,
        price_tick: None,
        amount_step: None,
        min_notional: None,
        public_rules: None,
    })
}

/// Parses a single `/v1/ticker` row into [`KrwQuote`].
/// Neither Upbit nor Bithumb carries bid/ask in `/v1/ticker` (`bid`/`ask` stay `None`).
pub(crate) fn parse_v1_ticker(
    venue: KrwVenue,
    row: &KrwJson,
    observed_at: UtcInstant,
) -> Result<KrwQuote, String> {
    let native = row
        .get("market")
        .and_then(KrwJson::as_str)
        .ok_or_else(|| "missing_ticker_market".to_owned())?;
    let sym = parse_krw_v1_native_symbol(native)?;
    let currency = Currency::new(sym.quote.clone()).map_err(|_| "invalid_currency".to_owned())?;
    let trade_price = row
        .get("trade_price")
        .and_then(KrwJson::as_decimal)
        .filter(|d| *d > Decimal::ZERO)
        .ok_or_else(|| "invalid_trade_price".to_owned())?;
    let price = make_price(trade_price, &currency)?;
    let high = opt_price(row.get("high_price"), &currency)?;
    let low = opt_price(row.get("low_price"), &currency)?;
    let volume = row
        .get("acc_trade_volume_24h")
        .or_else(|| row.get("acc_trade_volume"))
        .and_then(KrwJson::as_decimal);
    let quote_volume = row
        .get("acc_trade_price_24h")
        .or_else(|| row.get("acc_trade_price"))
        .and_then(KrwJson::as_decimal);
    let timestamp_ms = row.get("timestamp").and_then(KrwJson::as_i64).unwrap_or(0);
    Ok(KrwQuote {
        provider: venue,
        market: Market::Crypto,
        product: Product::Spot,
        symbol: sym.canonical,
        price,
        bid: None,
        ask: None,
        high,
        low,
        volume,
        quote_volume,
        timestamp_ms,
        observed_at,
    })
}

/// Parses a single `/v1/orderbook` row into [`KrwOrderBook`], capping levels to `limit`.
pub(crate) fn parse_v1_orderbook(
    venue: KrwVenue,
    symbol: &str,
    row: &KrwJson,
    limit: usize,
    observed_at: UtcInstant,
) -> Result<KrwOrderBook, String> {
    let units = row
        .get("orderbook_units")
        .and_then(KrwJson::as_array)
        .ok_or_else(|| "missing_orderbook_units".to_owned())?;
    let mut bids = Vec::new();
    let mut asks = Vec::new();
    for unit in units.iter().take(limit) {
        let bid_px = non_negative_dec(unit, "bid_price")?;
        let bid_sz = non_negative_dec(unit, "bid_size")?;
        let ask_px = non_negative_dec(unit, "ask_price")?;
        let ask_sz = non_negative_dec(unit, "ask_size")?;
        bids.push(KrwOrderBookEntry {
            price: bid_px,
            amount: bid_sz,
        });
        asks.push(KrwOrderBookEntry {
            price: ask_px,
            amount: ask_sz,
        });
    }
    let timestamp_ms = row.get("timestamp").and_then(KrwJson::as_i64).unwrap_or(0);
    Ok(KrwOrderBook {
        provider: venue,
        symbol: symbol.to_owned(),
        bids,
        asks,
        timestamp_ms,
        observed_at,
    })
}

/// Parses a single `/v1/candles/*` bar using `candle_date_time_utc` (bar-open UTC, NEVER `timestamp`).
pub(crate) fn parse_v1_candle(row: &KrwJson) -> Result<KrwCandle, String> {
    let dt_str = row
        .get("candle_date_time_utc")
        .and_then(KrwJson::as_str)
        .ok_or_else(|| "missing_candle_date_time_utc".to_owned())?;
    let timestamp_ms =
        parse_iso_to_unix_ms(dt_str).ok_or_else(|| "invalid_candle_date_time_utc".to_owned())?;
    let open = positive_dec(row, "opening_price")?;
    let high = positive_dec(row, "high_price")?;
    let low = positive_dec(row, "low_price")?;
    let close = positive_dec(row, "trade_price")?;
    let volume = non_negative_dec(row, "candle_acc_trade_volume")?;
    Ok(KrwCandle {
        timestamp_ms,
        open,
        high,
        low,
        close,
        volume,
    })
}

/// Parses a single `/v1/trades/ticks` row.
pub(crate) fn parse_v1_public_trade(symbol: &str, row: &KrwJson) -> Result<KrwPublicTrade, String> {
    let side = match row.get("ask_bid").and_then(KrwJson::as_str) {
        Some("ASK") => OrderSide::Sell,
        Some("BID") => OrderSide::Buy,
        Some(_) | None => return Err("invalid_ask_bid".to_owned()),
    };
    let id = row
        .get("sequential_id")
        .and_then(KrwJson::as_scalar_str)
        .unwrap_or("")
        .to_owned();
    let price = positive_dec(row, "trade_price")?;
    let amount = positive_dec(row, "trade_volume")?;
    let timestamp_ms = row.get("timestamp").and_then(KrwJson::as_i64).unwrap_or(0);
    Ok(KrwPublicTrade {
        id,
        symbol: symbol.to_owned(),
        side,
        price,
        amount,
        timestamp_ms,
    })
}

/// Parses a bare JSON array from `GET /v1/accounts` (omitting zero `free == 0 && locked == 0` rows).
pub(crate) fn parse_v1_balances(
    venue: KrwVenue,
    payload: &KrwJson,
    observed_at: UtcInstant,
) -> Result<KrwBalanceSnapshot, String> {
    let rows = payload
        .as_array()
        .ok_or_else(|| "balances_not_array".to_owned())?;
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    for row in rows {
        let code = row
            .get("currency")
            .and_then(KrwJson::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing_balance_currency".to_owned())?;
        if !seen.insert(code.to_ascii_uppercase()) {
            return Err("duplicate_balance_currency".to_owned());
        }
        let free = req_dec(row, "balance")?;
        let locked = req_dec(row, "locked")?;
        if free.is_sign_negative() || locked.is_sign_negative() {
            return Err("negative_balance".to_owned());
        }
        if free > Decimal::ZERO || locked > Decimal::ZERO {
            let asset =
                Currency::new(code.to_owned()).map_err(|_| "invalid_currency".to_owned())?;
            let free_money = Money::parse(&free.normalize().to_string(), asset.clone())
                .map_err(|_| "invalid_balance_money".to_owned())?;
            let locked_money = Money::parse(&locked.normalize().to_string(), asset.clone())
                .map_err(|_| "invalid_balance_money".to_owned())?;
            entries.push(AssetBalance {
                asset,
                free: free_money,
                locked: locked_money,
            });
        }
    }
    Ok(KrwBalanceSnapshot {
        provider: venue,
        market: Market::Crypto,
        product: Product::Spot,
        entries,
        available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
        observed_at,
    })
}

fn req_dec(row: &KrwJson, key: &str) -> Result<Decimal, String> {
    row.get(key)
        .and_then(KrwJson::as_decimal)
        .ok_or_else(|| format!("invalid_{key}"))
}

/// Absent, `null`, and `""` are `None`; a present but malformed number is an error, never `None`.
pub(crate) fn opt_dec(value: Option<&KrwJson>, err: &str) -> Result<Option<Decimal>, String> {
    match value {
        None | Some(KrwJson::Null) => Ok(None),
        Some(val) if val.as_str() == Some("") => Ok(None),
        Some(val) => val.as_decimal().map(Some).ok_or_else(|| err.to_owned()),
    }
}

/// `true` when the row names no market, or names exactly `canonical`.
pub(crate) fn row_market_matches(row: &KrwJson, canonical: &str) -> bool {
    row.get("market").is_none_or(|market| {
        market
            .as_str()
            .and_then(|native| parse_krw_v1_native_symbol(native).ok())
            .is_some_and(|parsed| parsed.canonical == canonical)
    })
}

fn non_negative_dec(row: &KrwJson, key: &str) -> Result<Decimal, String> {
    req_dec(row, key).and_then(|value| {
        (value >= Decimal::ZERO)
            .then_some(value)
            .ok_or_else(|| format!("negative_{key}"))
    })
}

fn positive_dec(row: &KrwJson, key: &str) -> Result<Decimal, String> {
    req_dec(row, key).and_then(|value| {
        (value > Decimal::ZERO)
            .then_some(value)
            .ok_or_else(|| format!("non_positive_{key}"))
    })
}

pub(crate) fn make_price(dec: Decimal, currency: &Currency) -> Result<Price, String> {
    Price::parse(&dec.normalize().to_string(), currency.clone())
        .map_err(|_| "invalid_price".to_owned())
}

pub(crate) fn opt_price(
    value: Option<&KrwJson>,
    currency: &Currency,
) -> Result<Option<Price>, String> {
    match opt_dec(value, "invalid_price")?.filter(|d| *d > Decimal::ZERO) {
        Some(dec) => make_price(dec, currency).map(Some),
        None => Ok(None),
    }
}
