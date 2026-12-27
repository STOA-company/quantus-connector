//! Strict LS Securities parsers for quotes, rules, balances, and US block extraction.
use qb_types::{time::UtcInstant, Observed};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::ls::{
        parse::{
            currency_for_market, decimal_to_money, decimal_to_price, normalize_account_no,
            parse_non_negative_decimal, parse_optional_positive_price, parse_positive_decimal,
            required_str,
        },
        types::{LsQuoteSnapshot, LsRulesSnapshot},
    },
    core::{
        AssetBalance, AvailableBalanceSemantics, BalanceSnapshot, Market, Product, Quote, Venue,
    },
};

pub(crate) fn parse_kr_t1101_quote(
    obj: &Map<String, Value>,
    symbol: &str,
    observed_at: UtcInstant,
) -> Observed<LsQuoteSnapshot> {
    match parse_kr_t1101_inner(obj, symbol, observed_at) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_kr_t1101_inner(
    obj: &Map<String, Value>,
    symbol: &str,
    observed_at: UtcInstant,
) -> Result<LsQuoteSnapshot, String> {
    let row = obj
        .get("t1101OutBlock")
        .and_then(Value::as_object)
        .ok_or_else(|| "ls_missing_t1101OutBlock".to_owned())?;
    if let Some(raw_code) = row.get("shcode") {
        if !raw_code.is_null() && raw_code.as_str() != Some(symbol) {
            return Err("ls_quote_symbol_mismatch".to_owned());
        }
    }
    let krw = currency_for_market(Market::Kr)?;
    let last_dec = parse_positive_decimal(row.get("price"), "price")?;
    let last = decimal_to_price(last_dec, &krw, "price")?;
    let mut bid = parse_optional_positive_price(row.get("bidho1"), &krw, "bidho1")?;
    let mut ask = parse_optional_positive_price(row.get("offerho1"), &krw, "offerho1")?;
    if let (Some(b), Some(a)) = (&bid, &ask) {
        let b_dec =
            Decimal::from_str_exact(&b.amount()).map_err(|_| "ls_invalid_bid".to_owned())?;
        let a_dec =
            Decimal::from_str_exact(&a.amount()).map_err(|_| "ls_invalid_ask".to_owned())?;
        if b_dec > a_dec {
            bid = None;
            ask = None;
        }
    }
    let prev_close = parse_optional_positive_price(row.get("jnilclose"), &krw, "jnilclose")?;
    Ok(LsQuoteSnapshot {
        quote: Quote {
            provider: Venue::Ls,
            market: Market::Kr,
            product: Product::Spot,
            symbol: symbol.to_owned(),
            price: last,
            observed_at,
        },
        bid,
        ask,
        prev_close,
        halted: None,
    })
}

pub(crate) fn parse_kr_t1102_rules(
    obj: &Map<String, Value>,
    symbol: &str,
    observed_at: UtcInstant,
) -> Observed<LsRulesSnapshot> {
    match parse_kr_t1102_inner(obj, symbol, observed_at) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_kr_t1102_inner(
    obj: &Map<String, Value>,
    symbol: &str,
    observed_at: UtcInstant,
) -> Result<LsRulesSnapshot, String> {
    let row = obj
        .get("t1102OutBlock")
        .and_then(Value::as_object)
        .ok_or_else(|| "ls_missing_t1102OutBlock".to_owned())?;
    if let Some(raw_code) = row.get("shcode") {
        if !raw_code.is_null() && raw_code.as_str() != Some(symbol) {
            return Err("ls_rules_symbol_mismatch".to_owned());
        }
    }
    let krw = currency_for_market(Market::Kr)?;
    let last_dec = parse_positive_decimal(row.get("price"), "price")?;
    let last_price = decimal_to_price(last_dec, &krw, "price")?;
    let up = parse_optional_positive_price(row.get("uplmtprice"), &krw, "uplmtprice")?;
    let down = parse_optional_positive_price(row.get("dnlmtprice"), &krw, "dnlmtprice")?;
    let (limit_up, limit_down) = match (up, down) {
        (Some(u), Some(d)) => {
            let u_dec = Decimal::from_str_exact(&u.amount())
                .map_err(|_| "ls_invalid_uplmtprice".to_owned())?;
            let d_dec = Decimal::from_str_exact(&d.amount())
                .map_err(|_| "ls_invalid_dnlmtprice".to_owned())?;
            if last_dec < d_dec || last_dec > u_dec {
                return Err("ls_daily_band_excludes_last_price".to_owned());
            }
            (Some(u), Some(d))
        }
        _ => (None, None),
    };
    Ok(LsRulesSnapshot {
        provider: Venue::Ls,
        market: Market::Kr,
        symbol: symbol.to_owned(),
        last_price,
        limit_up,
        limit_down,
        halted: None,
        observed_at,
    })
}

pub(crate) fn parse_us_quote_pair(
    g3101_obj: &Map<String, Value>,
    g3104_obj: &Map<String, Value>,
    symbol: &str,
    exchcd: &str,
    observed_at: UtcInstant,
) -> Observed<LsQuoteSnapshot> {
    match parse_us_quote_inner(g3101_obj, g3104_obj, symbol, exchcd, observed_at) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_us_quote_inner(
    g3101_obj: &Map<String, Value>,
    g3104_obj: &Map<String, Value>,
    symbol: &str,
    exchcd: &str,
    observed_at: UtcInstant,
) -> Result<LsQuoteSnapshot, String> {
    let row = g3101_obj
        .get("g3101OutBlock")
        .and_then(Value::as_object)
        .ok_or_else(|| "ls_missing_g3101OutBlock".to_owned())?;
    if required_str(row, "symbol")? != symbol
        || required_str(row, "currency")? != "USD"
        || required_str(row, "exchcd")? != exchcd
    {
        return Err("ls_us_quote_identity_mismatch".to_owned());
    }
    let suspend = row.get("suspend").and_then(Value::as_str);
    let sellonly = row.get("sellonly").and_then(Value::as_str);
    let halted = match (suspend, sellonly) {
        (Some("N"), Some("0")) => Some(false),
        (Some("Y"), _) | (_, Some("1" | "2")) => Some(true),
        _ => None,
    };
    let info = g3104_obj
        .get("g3104OutBlock")
        .and_then(Value::as_object)
        .ok_or_else(|| "ls_missing_g3104OutBlock".to_owned())?;
    let expected_key = format!("{exchcd}{symbol}");
    if required_str(info, "symbol")? != symbol
        || required_str(info, "currency")? != "USD"
        || required_str(info, "exchcd")? != exchcd
        || required_str(info, "keysymbol")? != expected_key
    {
        return Err("ls_us_prev_close_identity_mismatch".to_owned());
    }
    let usd = currency_for_market(Market::Us)?;
    let last_dec = parse_positive_decimal(row.get("price"), "price")?;
    let price = decimal_to_price(last_dec, &usd, "price")?;
    let prev_close = parse_optional_positive_price(info.get("pcls"), &usd, "pcls")?;
    Ok(LsQuoteSnapshot {
        quote: Quote {
            provider: Venue::Ls,
            market: Market::Us,
            product: Product::Spot,
            symbol: symbol.to_owned(),
            price,
            observed_at,
        },
        bid: None,
        ask: None,
        prev_close,
        halted,
    })
}

pub(crate) fn parse_kr_balance_object(
    obj: &Map<String, Value>,
    bound_account: Option<&str>,
    observed_at: UtcInstant,
) -> Observed<BalanceSnapshot> {
    match parse_kr_balance_inner(obj, bound_account, observed_at) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_kr_balance_inner(
    obj: &Map<String, Value>,
    bound_account: Option<&str>,
    observed_at: UtcInstant,
) -> Result<BalanceSnapshot, String> {
    if let (Some(bound), Some(blk1)) = (
        bound_account,
        obj.get("CSPAQ12200OutBlock1").and_then(Value::as_object),
    ) {
        if let Some(acnt) = blk1.get("AcntNo").and_then(Value::as_str) {
            if !acnt.trim().is_empty() && normalize_account_no(acnt) != normalize_account_no(bound)
            {
                return Err("ls_kr_balance_account_mismatch".to_owned());
            }
        }
    }
    let row = obj
        .get("CSPAQ12200OutBlock2")
        .and_then(Value::as_object)
        .ok_or_else(|| "ls_missing_CSPAQ12200OutBlock2".to_owned())?;
    let avail = parse_non_negative_decimal(row.get("MnyOrdAbleAmt"), "MnyOrdAbleAmt")?;
    let _eval = parse_non_negative_decimal(row.get("BalEvalAmt"), "BalEvalAmt")?;
    let krw = currency_for_market(Market::Kr)?;
    Ok(BalanceSnapshot {
        provider: Venue::Ls,
        market: Market::Kr,
        product: Product::Spot,
        entries: vec![AssetBalance {
            asset: krw.clone(),
            free: decimal_to_money(avail, &krw, "MnyOrdAbleAmt")?,
            locked: decimal_to_money(Decimal::ZERO, &krw, "locked")?,
        }],
        available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
        observed_at,
    })
}

pub(crate) fn parse_us_balance_object(
    obj: &Map<String, Value>,
    observed_at: UtcInstant,
) -> Observed<BalanceSnapshot> {
    match parse_us_balance_inner(obj, observed_at) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_us_balance_inner(
    obj: &Map<String, Value>,
    observed_at: UtcInstant,
) -> Result<BalanceSnapshot, String> {
    let rows = extract_us_block_rows(obj, "COSOQ00201OutBlock3")?;
    let usd_rows: Vec<&Map<String, Value>> = rows
        .into_iter()
        .filter(|r| r.get("CrcyCode").and_then(Value::as_str) == Some("USD"))
        .collect();
    let [usd_row] = usd_rows.as_slice() else {
        return Err("ls_us_balance_requires_single_usd_row".to_owned());
    };
    let avail = parse_non_negative_decimal(usd_row.get("FcurrOrdAbleAmt"), "FcurrOrdAbleAmt")?;
    let _eval = parse_non_negative_decimal(usd_row.get("FcurrEvalAmt"), "FcurrEvalAmt")?;
    let usd = currency_for_market(Market::Us)?;
    Ok(BalanceSnapshot {
        provider: Venue::Ls,
        market: Market::Us,
        product: Product::Spot,
        entries: vec![AssetBalance {
            asset: usd.clone(),
            free: decimal_to_money(avail, &usd, "FcurrOrdAbleAmt")?,
            locked: decimal_to_money(Decimal::ZERO, &usd, "locked")?,
        }],
        available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
        observed_at,
    })
}

pub(crate) fn extract_us_block_rows<'a>(
    obj: &'a Map<String, Value>,
    block: &str,
) -> Result<Vec<&'a Map<String, Value>>, String> {
    let raw = obj
        .get(block)
        .ok_or_else(|| format!("ls_missing_{block}"))?;
    match raw {
        Value::Array(items) => items
            .iter()
            .map(|item| {
                item.as_object()
                    .ok_or_else(|| format!("ls_invalid_{block}_row"))
            })
            .collect(),
        Value::Object(single) => Ok(vec![single]),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {
            Err(format!("ls_invalid_{block}"))
        }
    }
}
