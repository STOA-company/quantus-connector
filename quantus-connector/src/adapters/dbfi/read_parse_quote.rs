//! DBFI KR & US current price quote and order-book response parsers.
use qb_types::{time::UtcInstant, Currency, Observed, Price};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::dbfi::{
        read_parse::{
            currency_for_market, decimal_to_price, first_non_empty, parse_non_negative_decimal,
            parse_optional_qty, parse_whole_u64, u64_to_qty,
        },
        types::{DbfiOrderBookLevel, DbfiOrderBookSnapshot},
    },
    core::{parse_strict_decimal, Market, Product, Quote, Venue},
};

pub(crate) fn parse_quote_object(
    obj: &Map<String, Value>,
    market: Market,
    symbol: &str,
    observed_at: UtcInstant,
) -> Observed<Quote> {
    let Some(out) = obj.get("Out").and_then(Value::as_object) else {
        return Observed::Unknown {
            reason: "dbfi_missing_out".to_owned(),
        };
    };
    let Some(raw_price) = out
        .get("Prpr")
        .filter(|v| !v.is_null())
        .or_else(|| out.get("NowPrc").filter(|v| !v.is_null()))
    else {
        return Observed::Unknown {
            reason: "dbfi_missing_price".to_owned(),
        };
    };
    let Some(price_text) = raw_price.as_str() else {
        return Observed::Unknown {
            reason: "dbfi_non_string_price".to_owned(),
        };
    };
    let Some(decimal) = parse_strict_decimal(price_text) else {
        return Observed::Unknown {
            reason: "dbfi_invalid_price".to_owned(),
        };
    };
    if decimal <= Decimal::ZERO {
        return Observed::Unknown {
            reason: "dbfi_non_positive_price".to_owned(),
        };
    }
    let Ok(currency) = currency_for_market(market) else {
        return Observed::Unknown {
            reason: "invalid_currency".to_owned(),
        };
    };
    let Ok(price) = Price::parse(price_text, currency) else {
        return Observed::Unknown {
            reason: "dbfi_invalid_price".to_owned(),
        };
    };
    Observed::Known(Quote {
        provider: Venue::Dbfi,
        market,
        product: Product::Spot,
        symbol: symbol.to_owned(),
        price,
        observed_at,
    })
}

pub(crate) fn parse_order_book_object(
    obj: &Map<String, Value>,
    market: Market,
    symbol: &str,
    observed_at: UtcInstant,
) -> Observed<DbfiOrderBookSnapshot> {
    match parse_order_book_inner(obj, market, symbol, observed_at) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_order_book_inner(
    obj: &Map<String, Value>,
    market: Market,
    symbol: &str,
    observed_at: UtcInstant,
) -> Result<DbfiOrderBookSnapshot, String> {
    let out = obj
        .get("Out")
        .and_then(Value::as_object)
        .ok_or_else(|| "dbfi_missing_out".to_owned())?;
    let ccy = currency_for_market(market)?;
    let mut asks = Vec::new();
    let mut bids = Vec::new();
    for idx in 1..=10 {
        if let Some(level) = parse_book_level(out, idx, true, &ccy)? {
            asks.push(level);
        }
        if let Some(level) = parse_book_level(out, idx, false, &ccy)? {
            bids.push(level);
        }
    }
    if let (Some(best_bid), Some(best_ask)) = (bids.first(), asks.first()) {
        let bid_dec = parse_strict_decimal(&best_bid.price.amount())
            .ok_or_else(|| "dbfi_invalid_best_bid".to_owned())?;
        let ask_dec = parse_strict_decimal(&best_ask.price.amount())
            .ok_or_else(|| "dbfi_invalid_best_ask".to_owned())?;
        if bid_dec > ask_dec {
            return Err("dbfi_crossed_order_book".to_owned());
        }
    }
    Ok(DbfiOrderBookSnapshot {
        provider: Venue::Dbfi,
        market,
        symbol: symbol.to_owned(),
        asks,
        bids,
        total_ask_qty: parse_optional_qty(out.get("TotAskQty"), "TotAskQty")?,
        total_bid_qty: parse_optional_qty(out.get("TotBidQty"), "TotBidQty")?,
        observed_at,
    })
}

fn parse_book_level(
    out: &Map<String, Value>,
    idx: usize,
    is_ask: bool,
    ccy: &Currency,
) -> Result<Option<DbfiOrderBookLevel>, String> {
    let (k1, k2, k3, q1, q2, q3) = if is_ask {
        (
            format!("AskPrc{idx}"),
            format!("Askp{idx}"),
            format!("AstkAskPrc{idx}"),
            format!("AskQty{idx}"),
            format!("AskpRsqn{idx}"),
            format!("AstkAskQty{idx}"),
        )
    } else {
        (
            format!("BidPrc{idx}"),
            format!("Bidp{idx}"),
            format!("AstkBidPrc{idx}"),
            format!("BidQty{idx}"),
            format!("BidpRsqn{idx}"),
            format!("AstkBidQty{idx}"),
        )
    };
    let Some(prc_val) = first_non_empty(out, &[&k1, &k2, &k3]) else {
        return Ok(None);
    };
    let prc_dec = parse_non_negative_decimal(Some(prc_val), &k1)?;
    if prc_dec.is_zero() {
        return Ok(None);
    }
    let qty_val =
        first_non_empty(out, &[&q1, &q2, &q3]).ok_or_else(|| format!("dbfi_missing_{q1}"))?;
    let qty_u64 = parse_whole_u64(Some(qty_val), &q1)?;
    Ok(Some(DbfiOrderBookLevel {
        price: decimal_to_price(prc_dec, ccy, &k1)?,
        quantity: u64_to_qty(qty_u64, &q1)?,
    }))
}
