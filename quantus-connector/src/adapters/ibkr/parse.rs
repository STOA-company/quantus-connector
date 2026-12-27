//! Exact-Decimal parsers for IBKR Client Portal Web API 2.41.0 option endpoints.
use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::ibkr::types::{
        IbkrCalendarDate, IbkrHistoryBar, IbkrHistorySource, IbkrOptionContract, IbkrOptionError,
        IbkrOptionQuote, IbkrOptionRight, IbkrStrikes, IBKR_FIELD_ASK, IBKR_FIELD_ASK_SIZE,
        IBKR_FIELD_AVAILABILITY, IBKR_FIELD_BID, IBKR_FIELD_BID_SIZE, IBKR_FIELD_DELTA,
        IBKR_FIELD_IV_PCT, IBKR_FIELD_LAST, IBKR_FIELD_OPEN_INTEREST, IBKR_FIELD_VOLUME,
    },
    core::parse_strict_decimal,
};

const META_KEYS: [&str; 7] = [
    "conid",
    "conidEx",
    "_updated",
    "6119",
    "server_id",
    IBKR_FIELD_AVAILABILITY,
    "topic",
];

fn value_to_text(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Null => String::new(),
        Value::Array(_) | Value::Object(_) => val.to_string(),
    }
}

fn parse_dec_value(val: &Value) -> Option<Decimal> {
    match val {
        Value::String(s) => parse_strict_decimal(s.trim()),
        Value::Number(n) => parse_strict_decimal(&n.to_string()),
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
    }
}

pub(crate) fn parse_i64_value(val: Option<&Value>) -> Option<i64> {
    match val {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        Some(Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_)) | None => None,
    }
}

/// Parses `/iserver/secdef/search` returning `(conid, months)` for the first matching OPT row.
pub(crate) fn parse_secdef_search(
    symbol: &str,
    body: &Value,
) -> Result<(i64, Vec<String>), IbkrOptionError> {
    let rows = body
        .as_array()
        .ok_or_else(|| IbkrOptionError::InvalidResponse {
            reason: "secdef/search: expected a list".to_owned(),
        })?;
    let wanted = symbol.to_ascii_uppercase();
    let matching: Vec<&Map<String, Value>> = rows
        .iter()
        .filter_map(Value::as_object)
        .filter(|obj| {
            obj.get("symbol")
                .and_then(Value::as_str)
                .is_some_and(|s| s.to_ascii_uppercase() == wanted)
        })
        .collect();
    if matching.is_empty() {
        return Err(IbkrOptionError::UnderlyingNotFound {
            symbol: symbol.to_owned(),
        });
    }
    for row in matching {
        let Some(sections) = row.get("sections").and_then(Value::as_array) else {
            continue;
        };
        for sec in sections.iter().filter_map(Value::as_object) {
            if sec.get("secType").and_then(Value::as_str) == Some("OPT") {
                let conid = parse_i64_value(row.get("conid")).ok_or_else(|| {
                    IbkrOptionError::InvalidResponse {
                        reason: "secdef/search: bad conid".to_owned(),
                    }
                })?;
                let months = sec
                    .get("months")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .split(';')
                    .filter(|m| !m.is_empty())
                    .map(str::to_owned)
                    .collect();
                return Ok((conid, months));
            }
        }
    }
    Err(IbkrOptionError::NoOptionSection {
        symbol: symbol.to_owned(),
    })
}

pub(crate) fn parse_secdef_strikes(
    conid: i64,
    month: &str,
    body: &Value,
) -> Result<IbkrStrikes, IbkrOptionError> {
    let obj = body
        .as_object()
        .ok_or_else(|| IbkrOptionError::InvalidResponse {
            reason: "secdef/strikes: expected an object".to_owned(),
        })?;
    let parse_side = |key: &str| -> Vec<Decimal> {
        obj.get(key)
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(parse_dec_value).collect())
            .unwrap_or_default()
    };
    let call = parse_side("call");
    let put = parse_side("put");
    if call.is_empty() && put.is_empty() {
        return Err(IbkrOptionError::NoStrikes {
            conid,
            month: month.to_owned(),
        });
    }
    Ok(IbkrStrikes { call, put })
}

pub(crate) fn parse_secdef_info(
    conid: i64,
    month: &str,
    fallback_strike: Decimal,
    right: IbkrOptionRight,
    body: &Value,
) -> Result<Vec<IbkrOptionContract>, IbkrOptionError> {
    let slice: Vec<&Value> = match body {
        Value::Array(arr) => arr.iter().collect(),
        other @ (Value::Null
        | Value::Bool(_)
        | Value::Number(_)
        | Value::String(_)
        | Value::Object(_)) => vec![other],
    };
    let mut contracts = Vec::new();
    for item in slice {
        let Some(row) = item.as_object() else {
            continue;
        };
        if row.get("right").and_then(Value::as_str) != Some(right.as_wire_str()) {
            continue;
        }
        let Some(opt_conid) = parse_i64_value(row.get("conid")) else {
            continue;
        };
        let maturity_raw = row.get("maturityDate").and_then(|v| match v {
            Value::Null => None,
            other @ (Value::Bool(_)
            | Value::Number(_)
            | Value::String(_)
            | Value::Array(_)
            | Value::Object(_)) => Some(value_to_text(other)),
        });
        let maturity = maturity_raw
            .as_deref()
            .and_then(IbkrCalendarDate::parse_yyyymmdd);
        let strike = row
            .get("strike")
            .and_then(parse_dec_value)
            .unwrap_or(fallback_strike);
        contracts.push(IbkrOptionContract {
            conid: opt_conid,
            symbol: row
                .get("ticker")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            right,
            strike,
            maturity,
            maturity_raw,
            exchange: row
                .get("exchange")
                .and_then(Value::as_str)
                .map(str::to_owned),
            currency: row
                .get("currency")
                .and_then(Value::as_str)
                .map(str::to_owned),
        });
    }
    if contracts.is_empty() {
        return Err(IbkrOptionError::ContractNotFound {
            conid,
            month: month.to_owned(),
        });
    }
    Ok(contracts)
}

/// Parses one merged snapshot row, preserving `0.00` bids, `C`/`H` last prefixes, and raw unverified values.
pub(crate) fn parse_snapshot_quote(conid: i64, row: &Map<String, Value>) -> IbkrOptionQuote {
    let mut raw = BTreeMap::new();
    for (k, v) in row {
        if !META_KEYS.contains(&k.as_str()) {
            raw.insert(k.clone(), value_to_text(v));
        }
    }
    let availability = row
        .get(IBKR_FIELD_AVAILABILITY)
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut quote = IbkrOptionQuote {
        conid,
        last: None,
        last_is_prev_close: false,
        halted: false,
        bid: None,
        ask: None,
        bid_size: None,
        ask_size: None,
        volume: None,
        open_interest: None,
        iv_pct: None,
        delta: None,
        availability,
        has_data: !raw.is_empty(),
        unverified: Vec::new(),
        raw,
    };
    let field_nums = [
        IBKR_FIELD_LAST,
        IBKR_FIELD_BID,
        IBKR_FIELD_ASK,
        IBKR_FIELD_ASK_SIZE,
        IBKR_FIELD_BID_SIZE,
        IBKR_FIELD_VOLUME,
        IBKR_FIELD_IV_PCT,
        IBKR_FIELD_DELTA,
        IBKR_FIELD_OPEN_INTEREST,
    ];
    for num in field_nums {
        let Some(raw_text) = quote.raw.get(num).cloned() else {
            continue;
        };
        let mut text = raw_text.trim();
        if num == IBKR_FIELD_LAST {
            if let Some(rest) = text.strip_prefix('C') {
                quote.last_is_prev_close = true;
                text = rest;
            } else if let Some(rest) = text.strip_prefix('H') {
                quote.halted = true;
                text = rest;
            }
        }
        if text.is_empty() {
            continue;
        }
        match parse_strict_decimal(text) {
            Some(dec) => assign_quote_field(&mut quote, num, dec),
            None => quote.unverified.push(num.to_owned()),
        }
    }
    quote
}

fn assign_quote_field(q: &mut IbkrOptionQuote, num: &str, value: Decimal) {
    match num {
        IBKR_FIELD_LAST => q.last = Some(value),
        IBKR_FIELD_BID => q.bid = Some(value),
        IBKR_FIELD_ASK => q.ask = Some(value),
        IBKR_FIELD_ASK_SIZE => q.ask_size = Some(value),
        IBKR_FIELD_BID_SIZE => q.bid_size = Some(value),
        IBKR_FIELD_VOLUME => q.volume = Some(value),
        IBKR_FIELD_IV_PCT => q.iv_pct = Some(value),
        IBKR_FIELD_DELTA => q.delta = Some(value),
        IBKR_FIELD_OPEN_INTEREST => q.open_interest = Some(value),
        _ => {}
    }
}

/// Parses `/iserver/marketdata/history` bars.
///
/// For `Bid_Ask`, `Midpoint`, and any non-`Last` source, `volume` is strictly `None`
/// (OpenAPI documents `v` as "Always returns 0" = no value).
pub(crate) fn parse_history_bars(
    body: &Value,
    source: &IbkrHistorySource,
) -> Result<Vec<IbkrHistoryBar>, IbkrOptionError> {
    let data = body
        .as_object()
        .and_then(|o| o.get("data"))
        .and_then(Value::as_array)
        .ok_or_else(|| IbkrOptionError::InvalidResponse {
            reason: "marketdata/history: no data array".to_owned(),
        })?;
    let keep_volume = source.has_volume();
    let mut bars = Vec::with_capacity(data.len());
    for item in data {
        let bad = || IbkrOptionError::InvalidResponse {
            reason: "marketdata/history: bad bar".to_owned(),
        };
        let obj = item.as_object().ok_or_else(bad)?;
        let time_unix_ms = parse_i64_value(obj.get("t")).ok_or_else(bad)?;
        let open = obj.get("o").and_then(parse_dec_value).ok_or_else(bad)?;
        let high = obj.get("h").and_then(parse_dec_value).ok_or_else(bad)?;
        let low = obj.get("l").and_then(parse_dec_value).ok_or_else(bad)?;
        let close = obj.get("c").and_then(parse_dec_value).ok_or_else(bad)?;
        let volume = if keep_volume {
            obj.get("v").and_then(parse_dec_value)
        } else {
            None
        };
        bars.push(IbkrHistoryBar {
            time_unix_ms,
            open,
            high,
            low,
            close,
            volume,
        });
    }
    Ok(bars)
}

pub(crate) fn parse_unsubscribe_all(body: &Value) -> Result<bool, IbkrOptionError> {
    body.as_object()
        .and_then(|o| o.get("unsubscribed"))
        .and_then(Value::as_bool)
        .ok_or_else(|| IbkrOptionError::InvalidResponse {
            reason: "unsubscribeall: no 'unsubscribed' key".to_owned(),
        })
}
