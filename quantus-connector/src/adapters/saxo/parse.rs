//! Exact-Decimal parsers and float-free JSON encoders for Saxo OpenAPI payloads.
use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::{
        digitalx::parse::{parse_id_string, parse_val_decimal},
        ibkr::parse::parse_i64_value,
        saxo::{
            http::SaxoTransport,
            types::{SaxoBalance, SaxoOrderSnapshot, SaxoOrderStatus, SaxoOrderType, SaxoPosition},
        },
    },
    order::OrderSide,
};

const OPEN_STATUSES: [&str; 7] = [
    "Working",
    "WorkingLockedCancelPending",
    "WorkingLockedChangePending",
    "NotWorking",
    "NotWorkingLockedCancelPending",
    "NotWorkingLockedChangePending",
    "LockedPlacementPending",
];

fn parse_buy_sell(raw: Option<&str>) -> Option<OrderSide> {
    match raw? {
        "Buy" => Some(OrderSide::Buy),
        "Sell" => Some(OrderSide::Sell),
        _ => None,
    }
}

fn parse_nonzero_price(val: Option<&Value>) -> Option<Decimal> {
    match val {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.trim().is_empty() => None,
        Some(v) => parse_val_decimal(Some(v)).filter(|d| !d.is_zero()),
    }
}

pub(crate) fn parse_saxo_balance(data: &Value) -> Result<SaxoBalance, String> {
    let obj = data
        .as_object()
        .ok_or_else(|| "saxo_balance_not_object".to_owned())?;
    let currency = obj
        .get("Currency")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "saxo_balance_missing_currency".to_owned())?
        .to_owned();
    let cash_available = parse_val_decimal(obj.get("CashAvailableForTrading"))
        .ok_or_else(|| "saxo_balance_invalid_cash".to_owned())?;
    let position_value = match (obj.get("TotalValue"), obj.get("CashBalance")) {
        (Some(t), Some(c)) if !t.is_null() && !c.is_null() => {
            let total = parse_val_decimal(Some(t))
                .ok_or_else(|| "saxo_balance_invalid_total".to_owned())?;
            let cash_bal = parse_val_decimal(Some(c))
                .ok_or_else(|| "saxo_balance_invalid_cash_balance".to_owned())?;
            total
                .checked_sub(cash_bal)
                .ok_or_else(|| "saxo_balance_overflow".to_owned())?
                .max(Decimal::ZERO)
        }
        _ => Decimal::ZERO,
    };
    Ok(SaxoBalance {
        currency,
        cash_available,
        position_value,
    })
}

type PositionLeg = (Decimal, Decimal, Decimal);
type PositionGroups = BTreeMap<(i64, String), Vec<PositionLeg>>;

/// Parses `/port/v1/positions/me`, refusing negative short positions.
pub(crate) fn parse_saxo_positions(
    transport: &SaxoTransport,
    rows: &[Map<String, Value>],
) -> Result<Vec<SaxoPosition>, String> {
    let mut grouped: PositionGroups = BTreeMap::new();
    for row in rows {
        let base = row
            .get("PositionBase")
            .and_then(Value::as_object)
            .ok_or_else(|| "saxo_position_missing_base".to_owned())?;
        let view = row.get("PositionView").and_then(Value::as_object);
        let signed = parse_val_decimal(base.get("Amount"))
            .ok_or_else(|| "saxo_position_invalid_amount".to_owned())?;
        if signed < Decimal::ZERO {
            return Err("saxo_short_position_unsupported".to_owned());
        }
        if signed.is_zero() {
            continue;
        }
        let uic = parse_i64_value(base.get("Uic"))
            .ok_or_else(|| "saxo_position_missing_uic".to_owned())?;
        let asset = base
            .get("AssetType")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "saxo_position_missing_asset_type".to_owned())?
            .to_owned();
        let open_px = parse_val_decimal(base.get("OpenPrice")).unwrap_or(Decimal::ZERO);
        let last_px = view
            .and_then(|v| parse_val_decimal(v.get("CurrentPrice")))
            .unwrap_or(open_px);
        grouped
            .entry((uic, asset))
            .or_default()
            .push((signed, open_px, last_px));
    }
    let mut out = Vec::with_capacity(grouped.len());
    for ((uic, asset), legs) in grouped {
        let mut total = Decimal::ZERO;
        let mut weighted = Decimal::ZERO;
        let mut last = Decimal::ZERO;
        for (qty, open_px, last_px) in legs {
            total = total
                .checked_add(qty)
                .ok_or_else(|| "saxo_position_qty_overflow".to_owned())?;
            let leg_val = qty
                .checked_mul(open_px)
                .ok_or_else(|| "saxo_position_value_overflow".to_owned())?;
            weighted = weighted
                .checked_add(leg_val)
                .ok_or_else(|| "saxo_position_value_overflow".to_owned())?;
            last = last_px;
        }
        let avg = weighted
            .checked_div(total)
            .ok_or_else(|| "saxo_position_div_zero".to_owned())?;
        let market_value = last
            .checked_mul(total)
            .ok_or_else(|| "saxo_position_mkt_value_overflow".to_owned())?;
        out.push(SaxoPosition {
            symbol: transport.display_symbol(uic, &asset),
            market: transport.market_of(uic, &asset),
            quantity: total,
            average_price: avg,
            last_price: last,
            market_value,
        });
    }
    Ok(out)
}

pub(crate) fn parse_saxo_order_row(
    transport: &SaxoTransport,
    row: &Map<String, Value>,
) -> Result<SaxoOrderSnapshot, String> {
    let order_id =
        parse_id_string(row.get("OrderId")).ok_or_else(|| "saxo_order_missing_id".to_owned())?;
    let uic = parse_i64_value(row.get("Uic")).ok_or_else(|| "saxo_order_missing_uic".to_owned())?;
    let asset = row
        .get("AssetType")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "saxo_order_missing_asset_type".to_owned())?;
    let amount = parse_val_decimal(row.get("Amount"))
        .ok_or_else(|| "saxo_order_invalid_amount".to_owned())?;
    let filled = match row.get("FilledAmount") {
        None | Some(Value::Null) => Decimal::ZERO,
        Some(v) => parse_val_decimal(Some(v))
            .ok_or_else(|| "saxo_order_invalid_filled_amount".to_owned())?,
    };
    if filled < Decimal::ZERO || filled > amount {
        return Err("saxo_order_filled_out_of_bounds".to_owned());
    }
    let remaining = amount
        .checked_sub(filled)
        .ok_or_else(|| "saxo_order_remaining_underflow".to_owned())?;
    let raw_status = row.get("Status").and_then(Value::as_str).unwrap_or("");
    let status = if raw_status == "Filled" && remaining.is_zero() {
        SaxoOrderStatus::Filled
    } else if raw_status == "Cancelled" || raw_status == "Expired" {
        SaxoOrderStatus::Cancelled
    } else if raw_status == "Rejected" {
        SaxoOrderStatus::Rejected
    } else if OPEN_STATUSES.contains(&raw_status) {
        if filled > Decimal::ZERO && remaining > Decimal::ZERO {
            SaxoOrderStatus::Partial
        } else {
            SaxoOrderStatus::Open
        }
    } else {
        SaxoOrderStatus::Unknown
    };
    let fill_price = if filled > Decimal::ZERO {
        parse_nonzero_price(row.get("AveragePrice"))
    } else {
        None
    };
    Ok(SaxoOrderSnapshot {
        order_id,
        symbol: transport.display_symbol(uic, asset),
        market: transport.market_of(uic, asset),
        side: parse_buy_sell(row.get("BuySell").and_then(Value::as_str)),
        order_type: row
            .get("OpenOrderType")
            .and_then(Value::as_str)
            .and_then(SaxoOrderType::from_wire_str),
        quantity: amount,
        price: parse_nonzero_price(row.get("Price")),
        filled,
        remaining,
        fill_price,
        status,
        external_reference: row
            .get("ExternalReference")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// Evaluates `/cs/v1/audit/orderactivities?EntryType=Last` rows for `order_id`.
///
/// Returns `Ok(None)` (stays `Unknown`) unless there is EXACTLY ONE matching row with
/// `Status` in `{FinalFill, Cancelled, Expired}` AND `SubStatus == "Confirmed"`, AND for
/// `Cancelled`/`Expired` an explicit `FilledAmount` (so partial fills are never hidden!).
pub(crate) fn parse_saxo_last_activity(
    transport: &SaxoTransport,
    order_id: &str,
    rows: &[Map<String, Value>],
) -> Result<Option<SaxoOrderSnapshot>, String> {
    let matching: Vec<&Map<String, Value>> = rows
        .iter()
        .filter(|r| parse_id_string(r.get("OrderId")).as_deref() == Some(order_id))
        .collect();
    let Some(row) = (if matching.len() == 1 {
        matching.first().copied()
    } else {
        None
    }) else {
        return Ok(None);
    };
    let status = match row.get("Status").and_then(Value::as_str) {
        Some("FinalFill") => SaxoOrderStatus::Filled,
        Some("Cancelled" | "Expired") => SaxoOrderStatus::Cancelled,
        _ => return Ok(None),
    };
    if row.get("SubStatus").and_then(Value::as_str) != Some("Confirmed") {
        return Ok(None);
    }
    let amount = parse_val_decimal(row.get("Amount"))
        .ok_or_else(|| "saxo_activity_invalid_amount".to_owned())?;
    let filled = match row.get("FilledAmount") {
        None | Some(Value::Null) => {
            if status != SaxoOrderStatus::Filled {
                return Ok(None);
            }
            amount
        }
        Some(Value::String(s)) if s.trim().is_empty() => {
            if status != SaxoOrderStatus::Filled {
                return Ok(None);
            }
            amount
        }
        Some(v) => parse_val_decimal(Some(v))
            .ok_or_else(|| "saxo_activity_invalid_filled_amount".to_owned())?,
    };
    if filled < Decimal::ZERO
        || filled > amount
        || (status == SaxoOrderStatus::Filled && filled != amount)
    {
        return Ok(None);
    }
    let remaining = amount
        .checked_sub(filled)
        .ok_or_else(|| "saxo_activity_remaining_underflow".to_owned())?;
    let uic = parse_i64_value(row.get("Uic")).unwrap_or(0);
    let asset = row.get("AssetType").and_then(Value::as_str).unwrap_or("");
    let fill_price = if filled > Decimal::ZERO {
        parse_nonzero_price(row.get("AveragePrice"))
            .or_else(|| parse_nonzero_price(row.get("ExecutionPrice")))
    } else {
        None
    };
    Ok(Some(SaxoOrderSnapshot {
        order_id: order_id.to_owned(),
        symbol: transport.display_symbol(uic, asset),
        market: transport.market_of(uic, asset),
        side: parse_buy_sell(row.get("BuySell").and_then(Value::as_str)),
        order_type: None,
        quantity: amount,
        price: None,
        filled,
        remaining,
        fill_price,
        status,
        external_reference: None,
    }))
}

/// Appends a JSON string literal safely escaped via `serde_json::to_string`.
pub(crate) fn push_json_str(out: &mut String, s: &str) -> Result<(), String> {
    let escaped = serde_json::to_string(s).map_err(|_| "saxo_json_escape_failed".to_owned())?;
    out.push_str(&escaped);
    Ok(())
}
