//! Strict pure parsers for GRVT order rows, open orders lists, and paginated fill history.
use std::collections::BTreeMap;

use qb_types::{time::UtcInstant, Currency, Observed, Price, Qty};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    adapters::grvt::{
        env::{format_grvt_decimal, normalize_grvt_perp_instrument},
        errors::{GrvtOrderStatus, GrvtRejectReason},
        read::{GrvtOrderLookup, GrvtOrderStatusSnapshot},
    },
    core::{is_clean_text, parse_strict_decimal},
    order::OrderSide,
    page::Page,
    reconcile::RecordedFill,
};

pub(crate) struct ParsedGrvtFill {
    pub(crate) instrument: String,
    pub(crate) order_id: String,
    pub(crate) client_order_id: Option<String>,
    pub(crate) fill: RecordedFill,
}

pub(crate) fn is_empty_grvt_order_id(raw: Option<&str>) -> bool {
    matches!(raw, None | Some("" | "0" | "0x0" | "0x00"))
}

pub(crate) fn verify_single_order_reply(
    reply: &Value,
    expected_native: &str,
    lookup: &GrvtOrderLookup,
    observed_at: UtcInstant,
) -> Observed<GrvtOrderStatusSnapshot> {
    let Some(row) = reply.get("result") else {
        return Observed::Unknown {
            reason: "grvt_order_missing_result".to_owned(),
        };
    };
    let snap = match parse_order_row(row, Some(expected_native), observed_at) {
        Ok(s) => s,
        Err(reason) => return Observed::Unknown { reason },
    };
    if let Some(expected_oid) = &lookup.order_id {
        if snap.order_id.as_deref() != Some(expected_oid.as_str()) {
            return Observed::Unknown {
                reason: "grvt_order_id_mismatch".to_owned(),
            };
        }
    }
    if let Some(expected_cid) = &lookup.client_order_id {
        if snap.client_order_id.as_deref() != Some(expected_cid.as_str()) {
            return Observed::Unknown {
                reason: "grvt_order_client_order_id_mismatch".to_owned(),
            };
        }
    }
    Observed::Known(snap)
}

pub(crate) fn parse_open_orders_list(
    reply: &Value,
    expected_native: Option<&str>,
    observed_at: UtcInstant,
) -> Observed<Vec<GrvtOrderStatusSnapshot>> {
    let Some(rows) = reply.get("result").and_then(Value::as_array) else {
        return Observed::Unknown {
            reason: "grvt_open_orders_missing_result".to_owned(),
        };
    };
    let mut seen: BTreeMap<String, GrvtOrderStatusSnapshot> = BTreeMap::new();
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let snap = match parse_order_row(row, expected_native, observed_at) {
            Ok(s) => s,
            Err(reason) => return Observed::Unknown { reason },
        };
        let Some(oid) = snap.order_id.clone() else {
            return Observed::Unknown {
                reason: "grvt_open_order_missing_order_id".to_owned(),
            };
        };
        if let Some(existing) = seen.get(&oid) {
            if existing != &snap {
                return Observed::Unknown {
                    reason: "grvt_open_orders_conflicting_duplicate".to_owned(),
                };
            }
        } else {
            seen.insert(oid, snap.clone());
            out.push(snap);
        }
    }
    Observed::Known(out)
}

pub(crate) fn parse_order_row(
    row: &Value,
    expected_native: Option<&str>,
    observed_at: UtcInstant,
) -> Result<GrvtOrderStatusSnapshot, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "grvt_order_row_not_object".to_owned())?;
    let (instrument, side, size_dec, limit_raw) = parse_order_single_leg(obj, expected_native)?;
    let state = obj
        .get("state")
        .and_then(Value::as_object)
        .ok_or_else(|| "grvt_order_missing_state".to_owned())?;
    let status = GrvtOrderStatus::parse_allowlisted(state.get("status").and_then(Value::as_str))
        .ok_or_else(|| "grvt_order_missing_status".to_owned())?;
    if status == GrvtOrderStatus::Unrecognized {
        return Err("grvt_order_unrecognized_status".to_owned());
    }
    let reject_reason =
        GrvtRejectReason::parse_allowlisted(state.get("reject_reason").and_then(Value::as_str));
    let traded_dec = parse_first_array_decimal(state.get("traded_size"))?;
    if traded_dec > size_dec {
        return Err("grvt_order_filled_exceeds_size".to_owned());
    }
    let remaining_dec = size_dec
        .checked_sub(traded_dec)
        .ok_or_else(|| "grvt_order_remaining_underflow".to_owned())?;
    let usdt = Currency::new("USDT").map_err(|_| "grvt_currency_error".to_owned())?;
    let order_id = parse_optional_order_id(obj.get("order_id").and_then(Value::as_str))?;
    let client_order_id = obj
        .get("metadata")
        .and_then(Value::as_object)
        .and_then(|m| m.get("client_order_id"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok(GrvtOrderStatusSnapshot {
        order_id,
        client_order_id,
        instrument,
        side,
        is_market: obj
            .get("is_market")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        status,
        reject_reason,
        size: Qty::parse(&format_grvt_decimal(size_dec))
            .map_err(|_| "grvt_order_invalid_size".to_owned())?,
        traded_size: Qty::parse(&format_grvt_decimal(traded_dec))
            .map_err(|_| "grvt_order_invalid_traded_size".to_owned())?,
        remaining_qty: Qty::parse(&format_grvt_decimal(remaining_dec))
            .map_err(|_| "grvt_order_invalid_remaining".to_owned())?,
        limit_price: parse_optional_positive_price(limit_raw, &usdt)?,
        avg_fill_price: parse_optional_positive_price(
            state
                .get("avg_fill_price")
                .and_then(Value::as_array)
                .and_then(|a| a.first()),
            &usdt,
        )?,
        observed_at,
    })
}

fn parse_order_single_leg<'a>(
    obj: &'a serde_json::Map<String, Value>,
    expected_native: Option<&str>,
) -> Result<(String, OrderSide, Decimal, Option<&'a Value>), String> {
    let legs = obj
        .get("legs")
        .and_then(Value::as_array)
        .ok_or_else(|| "grvt_order_missing_legs".to_owned())?;
    let [leg_val] = legs.as_slice() else {
        return Err("grvt_order_invalid_leg_count".to_owned());
    };
    let leg = leg_val
        .as_object()
        .ok_or_else(|| "grvt_order_leg_not_object".to_owned())?;
    let inst_raw = leg
        .get("instrument")
        .and_then(Value::as_str)
        .ok_or_else(|| "grvt_order_missing_instrument".to_owned())?;
    let normalized = normalize_grvt_perp_instrument(inst_raw).map_err(str::to_owned)?;
    if let Some(expected) = expected_native {
        if normalized.native != expected {
            return Err("grvt_order_instrument_mismatch".to_owned());
        }
    }
    let side = match leg.get("is_buying_asset").and_then(Value::as_bool) {
        Some(true) => OrderSide::Buy,
        Some(false) => OrderSide::Sell,
        None => return Err("grvt_order_missing_side".to_owned()),
    };
    let size_dec = parse_json_decimal(leg.get("size"))
        .filter(|d| *d > Decimal::ZERO)
        .ok_or_else(|| "grvt_order_invalid_size".to_owned())?;
    Ok((normalized.native, side, size_dec, leg.get("limit_price")))
}

pub(crate) fn parse_fill_history_page(
    reply: &Value,
    expected_sub: &str,
    observed_at: UtcInstant,
) -> Observed<Page<ParsedGrvtFill>> {
    let Some(obj) = reply.as_object() else {
        return Observed::Unknown {
            reason: "grvt_fills_not_object".to_owned(),
        };
    };
    let Some(rows) = obj.get("result").and_then(Value::as_array) else {
        return Observed::Unknown {
            reason: "grvt_fills_missing_result".to_owned(),
        };
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        match parse_fill_row(row, expected_sub, observed_at) {
            Ok(fill) => items.push(fill),
            Err(reason) => return Observed::Unknown { reason },
        }
    }
    let next_cursor = match ["next", "next_cursor"]
        .iter()
        .find_map(|key| obj.get(*key).filter(|cursor| !cursor.is_null()))
    {
        None => None,
        Some(Value::String(cursor)) if cursor.is_empty() => None,
        Some(Value::String(cursor)) => Some(cursor.clone()),
        // Reading this as "no more pages" would silently drop fills.
        Some(_) => {
            return Observed::Unknown {
                reason: "grvt_fills_invalid_cursor".to_owned(),
            };
        }
    };
    let end = obj
        .get("end")
        .and_then(Value::as_bool)
        .unwrap_or(next_cursor.is_none());
    Observed::Known(Page {
        items,
        end,
        next_cursor,
        observed_at,
    })
}

fn parse_fill_row(
    row: &Value,
    expected_sub: &str,
    observed_at: UtcInstant,
) -> Result<ParsedGrvtFill, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "grvt_fill_row_not_object".to_owned())?;
    let sub_matches = match obj.get("sub_account_id") {
        None | Some(Value::Null) => true,
        Some(Value::String(sub)) => sub == expected_sub,
        Some(Value::Number(sub)) => sub.to_string() == expected_sub,
        Some(Value::Bool(_) | Value::Array(_) | Value::Object(_)) => false,
    };
    if !sub_matches {
        return Err("grvt_fill_sub_account_mismatch".to_owned());
    }
    let inst_raw = obj
        .get("instrument")
        .and_then(Value::as_str)
        .ok_or_else(|| "grvt_fill_missing_instrument".to_owned())?;
    let instrument = normalize_grvt_perp_instrument(inst_raw)
        .map_err(str::to_owned)?
        .native;
    let execution_id = obj
        .get("event_id")
        .and_then(Value::as_str)
        .filter(|s| is_clean_text(s))
        .or_else(|| {
            obj.get("trade_id")
                .and_then(Value::as_str)
                .filter(|s| is_clean_text(s))
        })
        .ok_or_else(|| "grvt_fill_missing_event_or_trade_id".to_owned())?
        .to_owned();
    let order_id = obj
        .get("order_id")
        .and_then(Value::as_str)
        .filter(|s| !is_empty_grvt_order_id(Some(s)) && is_clean_text(s))
        .ok_or_else(|| "grvt_fill_missing_order_id".to_owned())?
        .to_owned();
    let client_order_id = obj
        .get("client_order_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let size_dec = parse_json_decimal(obj.get("size"))
        .filter(|d| *d > Decimal::ZERO)
        .ok_or_else(|| "grvt_fill_invalid_size".to_owned())?;
    let price_dec = parse_json_decimal(obj.get("price"))
        .filter(|d| *d > Decimal::ZERO)
        .ok_or_else(|| "grvt_fill_invalid_price".to_owned())?;
    let usdt = Currency::new("USDT").map_err(|_| "grvt_currency_error".to_owned())?;
    let price = Price::parse(&format_grvt_decimal(price_dec), usdt)
        .map_err(|_| "grvt_fill_invalid_price".to_owned())?;
    let qty = Qty::parse(&format_grvt_decimal(size_dec))
        .map_err(|_| "grvt_fill_invalid_size".to_owned())?;
    let (sequence, occurred_at_unix_secs) = match parse_positive_unix_ns(obj.get("event_time")) {
        Some(ns) => (
            u64::try_from(ns).unwrap_or(0),
            i64::try_from(ns / 1_000_000_000)
                .unwrap_or_else(|_| observed_at.utc().unix_timestamp()),
        ),
        None => (0, observed_at.utc().unix_timestamp()),
    };
    Ok(ParsedGrvtFill {
        instrument,
        order_id,
        client_order_id,
        fill: RecordedFill {
            execution_id,
            qty,
            price,
            sequence,
            occurred_at_unix_secs,
        },
    })
}

fn parse_first_array_decimal(raw: Option<&Value>) -> Result<Decimal, String> {
    let first = raw.and_then(Value::as_array).and_then(|arr| arr.first());
    match first {
        None | Some(Value::Null) => Ok(Decimal::ZERO),
        Some(val) => parse_json_decimal(Some(val))
            .filter(|d| *d >= Decimal::ZERO)
            .ok_or_else(|| "grvt_order_invalid_traded_size".to_owned()),
    }
}

fn parse_optional_order_id(raw: Option<&str>) -> Result<Option<String>, String> {
    match raw {
        None => Ok(None),
        Some(s) if is_empty_grvt_order_id(Some(s)) => Ok(None),
        Some(s) if is_clean_text(s) => Ok(Some(s.to_owned())),
        Some(_) => Err("grvt_order_invalid_order_id".to_owned()),
    }
}

pub(crate) fn parse_json_decimal(raw: Option<&Value>) -> Option<Decimal> {
    match raw? {
        Value::String(s) => parse_strict_decimal(s.trim()),
        Value::Number(n) => parse_strict_decimal(&n.to_string()),
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
    }
}

pub(crate) fn parse_optional_positive_price(
    raw: Option<&Value>,
    currency: &Currency,
) -> Result<Option<Price>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(val) => {
            let dec = parse_json_decimal(Some(val))
                .ok_or_else(|| "grvt_invalid_price_value".to_owned())?;
            if dec.is_sign_negative() {
                return Err("grvt_negative_price_value".to_owned());
            }
            if dec.is_zero() {
                return Ok(None);
            }
            Price::parse(&format_grvt_decimal(dec), currency.clone())
                .map(Some)
                .map_err(|_| "grvt_invalid_price_value".to_owned())
        }
    }
}

pub(crate) fn parse_positive_unix_ns(raw: Option<&Value>) -> Option<i128> {
    match raw? {
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let ns = trimmed.parse::<i128>().ok()?;
            (ns > 0).then_some(ns)
        }
        Value::Number(num) => {
            let ns = i128::from(num.as_i64()?);
            (ns > 0).then_some(ns)
        }
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
    }
}
