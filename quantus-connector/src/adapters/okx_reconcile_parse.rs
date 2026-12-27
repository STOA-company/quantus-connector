//! Strict OKX V5 JSON parsing for read-only order status, pending orders, and fills endpoints.
use std::collections::BTreeMap;

use qb_types::{time::UtcInstant, Currency, Observed, Price, Qty};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::{
        okx_auth::is_valid_inst_id,
        okx_parse::{sanitize_okx_code, unwrap_okx_envelope},
        okx_reconcile::{OkxExchangeOrderState, OkxOrderLookup, OkxOrderStatusSnapshot},
    },
    core::{is_safe_identifier, parse_strict_decimal},
    order::OrderSide,
    page::Page,
    reconcile::RecordedFill,
};

pub(crate) struct ParsedOkxFill {
    pub(crate) inst_id: String,
    pub(crate) ord_id: String,
    pub(crate) cl_ord_id: Option<String>,
    pub(crate) side: Option<OrderSide>,
    pub(crate) fill: RecordedFill,
    pub(crate) cursor_id: String,
}

pub(crate) fn extract_okx_quote_currency(inst_id: &str) -> Result<Currency, String> {
    let mut parts = inst_id.split('-');
    let base = parts.next().unwrap_or_default();
    let quote = parts.next().unwrap_or_default();
    let third = parts.next();
    let extra = parts.next();
    if base.is_empty() || quote.is_empty() || extra.is_some() {
        return Err("okx_invalid_inst_id".to_owned());
    }
    if let Some(suffix) = third {
        if suffix != "SWAP" {
            return Err("okx_invalid_inst_id".to_owned());
        }
    }
    Currency::new(quote.to_ascii_uppercase()).map_err(|_| "okx_invalid_quote_currency".to_owned())
}

pub(crate) fn parse_single_order_status(
    body: &[u8],
    lookup: &OkxOrderLookup,
    observed_at: UtcInstant,
) -> Observed<OkxOrderStatusSnapshot> {
    let rows = match unwrap_okx_envelope(body) {
        Ok(rows) => rows,
        Err(reason) => return Observed::Unknown { reason },
    };
    let Some(first) = rows.first() else {
        return Observed::Unknown {
            reason: "okx_order_not_found".to_owned(),
        };
    };
    if rows.len() > 1 {
        return Observed::Unknown {
            reason: "okx_order_ambiguous_response".to_owned(),
        };
    }
    let snapshot = match parse_order_row_snapshot(first, observed_at) {
        Ok(snap) => snap,
        Err(reason) => return Observed::Unknown { reason },
    };
    if snapshot.inst_id != lookup.inst_id {
        return Observed::Unknown {
            reason: "okx_order_inst_id_mismatch".to_owned(),
        };
    }
    if let Some(expected_ord) = &lookup.ord_id {
        if &snapshot.ord_id != expected_ord {
            return Observed::Unknown {
                reason: "okx_order_ord_id_mismatch".to_owned(),
            };
        }
    }
    if let Some(expected_cl) = &lookup.cl_ord_id {
        if snapshot.cl_ord_id.as_deref() != Some(expected_cl.as_str()) {
            return Observed::Unknown {
                reason: "okx_order_cl_ord_id_mismatch".to_owned(),
            };
        }
    }
    Observed::Known(snapshot)
}

pub(crate) fn parse_open_orders_page(
    body: &[u8],
    expected_inst_id: Option<&str>,
    observed_at: UtcInstant,
) -> Observed<Page<OkxOrderStatusSnapshot>> {
    let rows = match unwrap_okx_envelope(body) {
        Ok(rows) => rows,
        Err(reason) => return Observed::Unknown { reason },
    };
    if rows.is_empty() {
        return Observed::Known(Page {
            items: Vec::new(),
            end: true,
            next_cursor: None,
            observed_at,
        });
    }
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        let snap = match parse_order_row_snapshot(row, observed_at) {
            Ok(snap) => snap,
            Err(reason) => return Observed::Unknown { reason },
        };
        if let Some(expected) = expected_inst_id {
            if snap.inst_id != expected {
                return Observed::Unknown {
                    reason: "okx_open_orders_inst_id_mismatch".to_owned(),
                };
            }
        }
        items.push(snap);
    }
    let next_cursor = items.last().map(|last| last.ord_id.clone());
    Observed::Known(Page {
        items,
        end: false,
        next_cursor,
        observed_at,
    })
}

pub(crate) fn dedup_open_orders(
    items: Vec<OkxOrderStatusSnapshot>,
) -> Result<Vec<OkxOrderStatusSnapshot>, String> {
    let mut seen: BTreeMap<String, OkxOrderStatusSnapshot> = BTreeMap::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Some(existing) = seen.get(&item.ord_id) {
            let matches = existing.cl_ord_id == item.cl_ord_id
                && existing.inst_id == item.inst_id
                && existing.state == item.state
                && existing.sz == item.sz
                && existing.acc_fill_sz == item.acc_fill_sz
                && existing.avg_px == item.avg_px;
            if !matches {
                return Err("okx_open_orders_conflicting_duplicate".to_owned());
            }
        } else {
            seen.insert(item.ord_id.clone(), item.clone());
            out.push(item);
        }
    }
    Ok(out)
}

pub(crate) fn parse_fills_page(
    body: &[u8],
    observed_at: UtcInstant,
) -> Observed<Page<ParsedOkxFill>> {
    let rows = match unwrap_okx_envelope(body) {
        Ok(rows) => rows,
        Err(reason) => return Observed::Unknown { reason },
    };
    if rows.is_empty() {
        return Observed::Known(Page {
            items: Vec::new(),
            end: true,
            next_cursor: None,
            observed_at,
        });
    }
    let mut items = Vec::with_capacity(rows.len());
    for row in &rows {
        let parsed = match parse_fill_row(row, observed_at) {
            Ok(item) => item,
            Err(reason) => return Observed::Unknown { reason },
        };
        items.push(parsed);
    }
    let next_cursor = items.last().map(|last| last.cursor_id.clone());
    Observed::Known(Page {
        items,
        end: false,
        next_cursor,
        observed_at,
    })
}

fn parse_order_row_snapshot(
    row: &Value,
    observed_at: UtcInstant,
) -> Result<OkxOrderStatusSnapshot, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "okx_order_row_not_object".to_owned())?;
    let ord_id = required_safe_str(obj, "ordId", "okx_order_missing_ord_id")?;
    let cl_ord_id = optional_clean_str(obj.get("clOrdId"), "okx_order_invalid_cl_ord_id")?;
    let inst_id = obj
        .get("instId")
        .and_then(Value::as_str)
        .filter(|val| is_valid_inst_id(val))
        .ok_or_else(|| "okx_order_invalid_inst_id".to_owned())?
        .to_owned();
    let quote_ccy = extract_okx_quote_currency(&inst_id)?;
    let state_str = obj
        .get("state")
        .and_then(Value::as_str)
        .ok_or_else(|| "okx_order_missing_state".to_owned())?;
    let state = parse_order_state(state_str)?;
    let sz_dec = parse_required_decimal(obj, "sz", "okx_order_invalid_sz")?;
    if sz_dec <= Decimal::ZERO {
        return Err("okx_order_non_positive_sz".to_owned());
    }
    let acc_fill_dec = parse_required_decimal(obj, "accFillSz", "okx_order_invalid_acc_fill_sz")?;
    if acc_fill_dec < Decimal::ZERO {
        return Err("okx_order_negative_acc_fill_sz".to_owned());
    }
    let sz_in_quote_ccy = is_quote_sized(obj, &inst_id)?;
    if !sz_in_quote_ccy && acc_fill_dec > sz_dec {
        return Err("okx_order_acc_fill_exceeds_sz".to_owned());
    }
    let avg_px = parse_optional_avg_px(obj.get("avgPx"), &quote_ccy)?;
    Ok(OkxOrderStatusSnapshot {
        ord_id,
        cl_ord_id,
        inst_id,
        state,
        sz: decimal_to_qty(sz_dec, "sz")?,
        acc_fill_sz: decimal_to_qty(acc_fill_dec, "acc_fill_sz")?,
        sz_in_quote_ccy,
        side: parse_optional_side(obj.get("side"))?,
        avg_px,
        observed_at,
    })
}

fn parse_fill_row(row: &Value, observed_at: UtcInstant) -> Result<ParsedOkxFill, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "okx_fill_row_not_object".to_owned())?;
    let inst_id = obj
        .get("instId")
        .and_then(Value::as_str)
        .filter(|val| is_valid_inst_id(val))
        .ok_or_else(|| "okx_fill_invalid_inst_id".to_owned())?
        .to_owned();
    let quote_ccy = extract_okx_quote_currency(&inst_id)?;
    if let Some(explicit_ccy) = optional_clean_str(obj.get("quoteCcy"), "okx_fill_invalid_ccy")? {
        let parsed_ccy = Currency::new(explicit_ccy.to_ascii_uppercase())
            .map_err(|_| "okx_fill_invalid_ccy".to_owned())?;
        if parsed_ccy != quote_ccy {
            return Err("okx_reconcile_fill_currency_mismatch".to_owned());
        }
    }
    let ord_id = required_safe_str(obj, "ordId", "okx_fill_missing_ord_id")?;
    let trade_id = required_safe_str(obj, "tradeId", "okx_fill_missing_trade_id")?;
    let cl_ord_id = optional_clean_str(obj.get("clOrdId"), "okx_fill_invalid_cl_ord_id")?;
    let fill_sz = parse_required_decimal(obj, "fillSz", "okx_fill_invalid_sz")?;
    if fill_sz <= Decimal::ZERO {
        return Err("okx_fill_non_positive_sz".to_owned());
    }
    let fill_px = parse_required_decimal(obj, "fillPx", "okx_fill_invalid_px")?;
    if fill_px <= Decimal::ZERO {
        return Err("okx_fill_non_positive_px".to_owned());
    }
    let (sequence, occurred_at_unix_secs) =
        parse_fill_timestamp(obj.get("ts"), &trade_id, observed_at)?;
    let cursor_id = match optional_clean_str(obj.get("billId"), "okx_fill_invalid_bill_id")? {
        Some(bill_id) if is_safe_identifier(&bill_id) => bill_id,
        Some(_) => return Err("okx_fill_invalid_bill_id".to_owned()),
        None => trade_id.clone(),
    };
    let price = Price::parse(&fill_px.normalize().to_string(), quote_ccy)
        .map_err(|_| "okx_fill_invalid_px".to_owned())?;
    Ok(ParsedOkxFill {
        inst_id,
        ord_id,
        cl_ord_id,
        side: parse_optional_side(obj.get("side"))?,
        fill: RecordedFill {
            execution_id: trade_id,
            qty: decimal_to_qty(fill_sz, "fill_sz")?,
            price,
            sequence,
            occurred_at_unix_secs,
        },
        cursor_id,
    })
}

/// OKX sizes a spot market buy in quote currency unless `tgtCcy` says `base_ccy`.
fn is_quote_sized(obj: &Map<String, Value>, inst_id: &str) -> Result<bool, String> {
    if inst_id.ends_with("-SWAP") {
        return Ok(false);
    }
    match optional_clean_str(obj.get("tgtCcy"), "okx_order_invalid_tgt_ccy")?.as_deref() {
        Some("quote_ccy") => Ok(true),
        Some("base_ccy") => Ok(false),
        Some(_) => Err("okx_order_invalid_tgt_ccy".to_owned()),
        None => Ok(obj.get("ordType").and_then(Value::as_str) == Some("market")
            && obj.get("side").and_then(Value::as_str) == Some("buy")),
    }
}

fn parse_optional_side(raw: Option<&Value>) -> Result<Option<OrderSide>, String> {
    match optional_clean_str(raw, "okx_invalid_side")?.as_deref() {
        None => Ok(None),
        Some("buy") => Ok(Some(OrderSide::Buy)),
        Some("sell") => Ok(Some(OrderSide::Sell)),
        Some(_) => Err("okx_invalid_side".to_owned()),
    }
}

fn parse_order_state(raw: &str) -> Result<OkxExchangeOrderState, String> {
    match raw {
        "live" => Ok(OkxExchangeOrderState::Live),
        "partially_filled" => Ok(OkxExchangeOrderState::PartiallyFilled),
        "filled" => Ok(OkxExchangeOrderState::Filled),
        "canceled" => Ok(OkxExchangeOrderState::Canceled),
        "mmp_canceled" => Ok(OkxExchangeOrderState::MmpCanceled),
        other => Err(format!(
            "okx_unknown_order_state_{}",
            sanitize_okx_code(other)
        )),
    }
}

fn parse_required_decimal(
    obj: &Map<String, Value>,
    field: &str,
    err_code: &str,
) -> Result<Decimal, String> {
    let text = obj
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| err_code.to_owned())?;
    parse_strict_decimal(text).ok_or_else(|| err_code.to_owned())
}

fn parse_optional_avg_px(
    raw: Option<&Value>,
    quote_ccy: &Currency,
) -> Result<Option<Price>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.is_empty() => Ok(None),
        Some(Value::String(text)) => {
            let dec =
                parse_strict_decimal(text).ok_or_else(|| "okx_order_invalid_avg_px".to_owned())?;
            if dec < Decimal::ZERO {
                return Err("okx_order_negative_avg_px".to_owned());
            }
            if dec.is_zero() {
                return Ok(None);
            }
            let px = Price::parse(&dec.normalize().to_string(), quote_ccy.clone())
                .map_err(|_| "okx_order_invalid_avg_px".to_owned())?;
            Ok(Some(px))
        }
        Some(_) => Err("okx_order_invalid_avg_px".to_owned()),
    }
}

fn parse_fill_timestamp(
    raw: Option<&Value>,
    trade_id: &str,
    observed_at: UtcInstant,
) -> Result<(u64, i64), String> {
    match raw {
        None | Some(Value::Null) => Ok((
            trade_id.parse::<u64>().unwrap_or(0),
            observed_at.utc().unix_timestamp(),
        )),
        Some(Value::String(text)) if text.is_empty() => Ok((
            trade_id.parse::<u64>().unwrap_or(0),
            observed_at.utc().unix_timestamp(),
        )),
        Some(Value::String(text)) => {
            let ms = text
                .parse::<i64>()
                .map_err(|_| "okx_fill_invalid_ts".to_owned())?;
            if ms < 0 {
                return Err("okx_fill_invalid_ts".to_owned());
            }
            let seq = u64::try_from(ms).map_err(|_| "okx_fill_invalid_ts".to_owned())?;
            Ok((seq, ms.div_euclid(1_000)))
        }
        Some(_) => Err("okx_fill_invalid_ts".to_owned()),
    }
}

fn required_safe_str(
    obj: &Map<String, Value>,
    field: &str,
    err_code: &str,
) -> Result<String, String> {
    obj.get(field)
        .and_then(Value::as_str)
        .filter(|val| is_safe_identifier(val))
        .map(str::to_owned)
        .ok_or_else(|| err_code.to_owned())
}

fn optional_clean_str(raw: Option<&Value>, err_code: &str) -> Result<Option<String>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.is_empty() => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(err_code.to_owned()),
    }
}

fn decimal_to_qty(value: Decimal, label: &str) -> Result<Qty, String> {
    Qty::parse(&value.normalize().to_string()).map_err(|_| format!("okx_reconcile_invalid_{label}"))
}
