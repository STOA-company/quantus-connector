//! Korbit v2 response parsers.
use qb_types::{time::UtcInstant, Currency};
use rust_decimal::Decimal;

use crate::{
    adapters::krw_common::{
        idempotency::parse_korbit_native_symbol,
        json::KrwJson,
        tick::{KrwMarket, KrwPublicRules, KrwTickLadder, TickLadderError},
        v1_parse::{make_price, opt_dec, opt_price},
        KrwCandle, KrwOrderBook, KrwOrderBookEntry, KrwPublicTrade, KrwQuote, KrwVenue,
    },
    core::{Market, Product},
    order::OrderSide,
};

/// Parses a single `/v2/currencyPairs` row (`status == "launched"` => `active = true`).
pub(crate) fn parse_korbit_market(row: &KrwJson) -> Result<(KrwMarket, Option<Decimal>), String> {
    let native = row
        .get("symbol")
        .and_then(KrwJson::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing_korbit_symbol".to_owned())?;
    let base_raw = row
        .get("baseCurrency")
        .and_then(KrwJson::as_str)
        .filter(|s| !s.is_empty());
    let quote_raw = row
        .get("quoteCurrency")
        .and_then(KrwJson::as_str)
        .filter(|s| !s.is_empty());
    let (base, quote) = match (base_raw, quote_raw) {
        (Some(b), Some(q)) => (b.to_ascii_uppercase(), q.to_ascii_uppercase()),
        _ => {
            let parsed = parse_korbit_native_symbol(native)?;
            (parsed.base, parsed.quote)
        }
    };
    let active = row.get("status").and_then(KrwJson::as_str) == Some("launched");
    let min_notional = opt_dec(row.get("minOrderValue"), "invalid_min_order_value")?;
    let max_notional = opt_dec(row.get("maxOrderValue"), "invalid_max_order_value")?;
    let market = KrwMarket {
        venue: KrwVenue::Korbit,
        symbol: format!("{base}/{quote}"),
        native: native.to_owned(),
        base,
        quote,
        active,
        warning: false,
        price_tick: None,
        amount_step: None,
        min_notional,
        public_rules: None,
    };
    Ok((market, max_notional))
}

/// Parses `GET /v2/tickSizePolicy?symbol={native}` data array into a validated [`KrwTickLadder`].
pub(crate) fn parse_korbit_tick_policy(
    native: &str,
    data: &KrwJson,
) -> Result<KrwTickLadder, TickLadderError> {
    let rows = data.as_array().ok_or(TickLadderError::Malformed)?;
    for row in rows {
        if row.get("symbol").and_then(KrwJson::as_str) != Some(native) {
            continue;
        }
        let tiers = row
            .get("tickSizePolicy")
            .and_then(KrwJson::as_array)
            .ok_or(TickLadderError::Malformed)?;
        if tiers.is_empty() {
            return Err(TickLadderError::Malformed);
        }
        let mut raw = Vec::with_capacity(tiers.len());
        for tier in tiers {
            let floor = tier
                .get("priceGte")
                .and_then(KrwJson::as_decimal)
                .ok_or(TickLadderError::Malformed)?;
            let tick = tier
                .get("tickSize")
                .and_then(KrwJson::as_decimal)
                .ok_or(TickLadderError::Malformed)?;
            raw.push((floor, tick));
        }
        return KrwTickLadder::from_tiers(raw).map_err(|_| TickLadderError::Malformed);
    }
    Err(TickLadderError::Malformed)
}

pub(crate) fn build_korbit_krw_rules(
    min_notional: Option<Decimal>,
    max_notional: Option<Decimal>,
    policy: Result<KrwTickLadder, TickLadderError>,
) -> KrwPublicRules {
    let (price_tick_ladder, price_tick_ladder_error) = match policy {
        Ok(ladder) => (Some(ladder), None),
        Err(err) => (None, Some(err)),
    };
    KrwPublicRules {
        amount_step: None,
        amount_step_scope: None,
        amount_rounding: None,
        min_quantity: None,
        min_notional,
        max_notional,
        price_tick_ladder,
        price_tick_ladder_error,
        // The rules come from pair and tick responses at runtime.
        source: None,
        verified_on: None,
    }
}

pub(crate) fn parse_korbit_ticker(
    symbol: &str,
    quote_code: &str,
    row: &KrwJson,
    observed_at: UtcInstant,
) -> Result<KrwQuote, String> {
    if !korbit_row_symbol_matches(row, symbol) {
        return Err("ticker_symbol_mismatch".to_owned());
    }
    let currency =
        Currency::new(quote_code.to_owned()).map_err(|_| "invalid_currency".to_owned())?;
    let close = row
        .get("close")
        .and_then(KrwJson::as_decimal)
        .filter(|d| *d > Decimal::ZERO)
        .ok_or_else(|| "invalid_close_price".to_owned())?;
    Ok(KrwQuote {
        provider: KrwVenue::Korbit,
        market: Market::Crypto,
        product: Product::Spot,
        symbol: symbol.to_owned(),
        price: make_price(close, &currency)?,
        bid: opt_price(row.get("bestBidPrice"), &currency)?,
        ask: opt_price(row.get("bestAskPrice"), &currency)?,
        high: opt_price(row.get("high"), &currency)?,
        low: opt_price(row.get("low"), &currency)?,
        volume: opt_dec(row.get("volume"), "invalid_volume")?,
        quote_volume: opt_dec(row.get("quoteVolume"), "invalid_quote_volume")?,
        timestamp_ms: row
            .get("lastTradedAt")
            .and_then(KrwJson::as_i64)
            .unwrap_or(0),
        observed_at,
    })
}

pub(crate) fn parse_korbit_orderbook(
    symbol: &str,
    data: &KrwJson,
    observed_at: UtcInstant,
) -> Result<KrwOrderBook, String> {
    let bids = parse_book_side(data.get("bids"))?;
    let asks = parse_book_side(data.get("asks"))?;
    let timestamp_ms = data.get("timestamp").and_then(KrwJson::as_i64).unwrap_or(0);
    Ok(KrwOrderBook {
        provider: KrwVenue::Korbit,
        symbol: symbol.to_owned(),
        bids,
        asks,
        timestamp_ms,
        observed_at,
    })
}

fn parse_book_side(raw: Option<&KrwJson>) -> Result<Vec<KrwOrderBookEntry>, String> {
    let rows = raw
        .and_then(KrwJson::as_array)
        .ok_or_else(|| "missing_book_side".to_owned())?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let price = row
            .get("price")
            .and_then(KrwJson::as_decimal)
            .filter(|d| *d > Decimal::ZERO)
            .ok_or_else(|| "invalid_book_price".to_owned())?;
        let amount = row
            .get("qty")
            .and_then(KrwJson::as_decimal)
            .filter(|d| *d >= Decimal::ZERO)
            .ok_or_else(|| "invalid_book_qty".to_owned())?;
        out.push(KrwOrderBookEntry { price, amount });
    }
    Ok(out)
}

pub(crate) fn parse_korbit_candle(row: &KrwJson) -> Result<KrwCandle, String> {
    let timestamp_ms = row
        .get("timestamp")
        .and_then(KrwJson::as_i64)
        .ok_or_else(|| "invalid_candle_timestamp".to_owned())?;
    let open = row
        .get("open")
        .and_then(KrwJson::as_decimal)
        .ok_or_else(|| "invalid_open".to_owned())?;
    let high = row
        .get("high")
        .and_then(KrwJson::as_decimal)
        .ok_or_else(|| "invalid_high".to_owned())?;
    let low = row
        .get("low")
        .and_then(KrwJson::as_decimal)
        .ok_or_else(|| "invalid_low".to_owned())?;
    let close = row
        .get("close")
        .and_then(KrwJson::as_decimal)
        .ok_or_else(|| "invalid_close".to_owned())?;
    let volume = row
        .get("volume")
        .and_then(KrwJson::as_decimal)
        .ok_or_else(|| "invalid_volume".to_owned())?;
    Ok(KrwCandle {
        timestamp_ms,
        open,
        high,
        low,
        close,
        volume,
    })
}

pub(crate) fn parse_korbit_public_trade(
    symbol: &str,
    row: &KrwJson,
) -> Result<KrwPublicTrade, String> {
    let is_buyer_taker = row
        .get("isBuyerTaker")
        .and_then(KrwJson::as_bool)
        .ok_or_else(|| "invalid_is_buyer_taker".to_owned())?;
    let id = row
        .get("tradeId")
        .and_then(KrwJson::as_scalar_str)
        .unwrap_or("")
        .to_owned();
    let price = row
        .get("price")
        .and_then(KrwJson::as_decimal)
        .ok_or_else(|| "invalid_price".to_owned())?;
    let amount = row
        .get("qty")
        .and_then(KrwJson::as_decimal)
        .ok_or_else(|| "invalid_qty".to_owned())?;
    let timestamp_ms = row.get("timestamp").and_then(KrwJson::as_i64).unwrap_or(0);
    Ok(KrwPublicTrade {
        id,
        symbol: symbol.to_owned(),
        side: if is_buyer_taker {
            OrderSide::Buy
        } else {
            OrderSide::Sell
        },
        price,
        amount,
        timestamp_ms,
    })
}

/// `true` when the row names no symbol, or names exactly `canonical` (`btc_krw` for `BTC/KRW`).
pub(crate) fn korbit_row_symbol_matches(row: &KrwJson, canonical: &str) -> bool {
    row.get("symbol").is_none_or(|symbol| {
        symbol
            .as_str()
            .and_then(|native| parse_korbit_native_symbol(native).ok())
            .is_some_and(|parsed| parsed.canonical == canonical)
    })
}
