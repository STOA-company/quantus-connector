//! Strict parsers for Bybit V5 linear positions and cross-scope USDC/inverse exposure pages.
use qb_types::{time::UtcInstant, Observed, Qty};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    adapters::bybit::{
        errors::BybitEnvelope,
        read_parse::{
            extract_next_page_cursor, parse_optional_non_negative_i64,
            parse_optional_positive_decimal, parse_optional_positive_price,
            parse_optional_signed_money, verify_category,
        },
        types::{
            from_native_symbol, BybitExposureOrder, BybitExposurePosition, BybitMarginMode,
            BybitPositionSide, BybitPositionSnapshot,
        },
    },
    core::{is_safe_identifier, parse_strict_decimal, Product},
    page::Page,
};

pub(crate) fn parse_positions_page(
    env: &BybitEnvelope,
    account_margin_mode: Option<BybitMarginMode>,
    observed_at: UtcInstant,
) -> Observed<Page<BybitPositionSnapshot>> {
    if let Err(reason) = verify_category(env, "linear") {
        return Observed::Unknown { reason };
    }
    let Some(rows) = env.result.get("list").and_then(Value::as_array) else {
        return Observed::Unknown {
            reason: "bybit_positions_missing_list".to_owned(),
        };
    };
    let next_cursor = match extract_next_page_cursor(&env.result) {
        Ok(cursor) => cursor,
        Err(reason) => return Observed::Unknown { reason },
    };
    let mut items = Vec::new();
    for row in rows {
        match parse_position_row(row, account_margin_mode, observed_at) {
            Ok(Some(pos)) => items.push(pos),
            Ok(None) => {}
            Err(reason) => return Observed::Unknown { reason },
        }
    }
    Observed::Known(Page {
        items,
        end: next_cursor.is_none(),
        next_cursor,
        observed_at,
    })
}

/// One position per symbol and side; a repeated row would double the reported exposure.
pub(crate) fn has_duplicate_position(positions: &[BybitPositionSnapshot]) -> bool {
    positions.iter().enumerate().any(|(idx, pos)| {
        positions
            .iter()
            .skip(idx.saturating_add(1))
            .any(|other| other.native_symbol == pos.native_symbol && other.side == pos.side)
    })
}

fn parse_position_row(
    row: &Value,
    account_margin_mode: Option<BybitMarginMode>,
    observed_at: UtcInstant,
) -> Result<Option<BybitPositionSnapshot>, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "bybit_position_non_object_row".to_owned())?;
    let size_text = obj
        .get("size")
        .and_then(Value::as_str)
        .ok_or_else(|| "bybit_position_missing_size".to_owned())?;
    let size_dec =
        parse_strict_decimal(size_text).ok_or_else(|| "bybit_position_invalid_size".to_owned())?;
    if size_dec < Decimal::ZERO {
        return Err("bybit_position_negative_size".to_owned());
    }
    if size_dec.is_zero() {
        return Ok(None);
    }
    let side = match obj.get("side").and_then(Value::as_str) {
        Some("Buy") => BybitPositionSide::Long,
        Some("Sell") => BybitPositionSide::Short,
        _ => return Err("bybit_position_unknown_side".to_owned()),
    };
    let native = obj
        .get("symbol")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "bybit_position_missing_symbol".to_owned())?;
    let (canonical, quote_ccy) = from_native_symbol(Product::Linear, native)
        .ok_or_else(|| "bybit_position_invalid_symbol".to_owned())?;
    let size = Qty::parse(&size_dec.normalize().to_string())
        .map_err(|_| "bybit_position_invalid_size".to_owned())?;
    Ok(Some(BybitPositionSnapshot {
        symbol: canonical,
        native_symbol: native.to_owned(),
        side,
        size,
        avg_price: parse_optional_positive_price(obj.get("avgPrice"), &quote_ccy, "avg_price")?,
        unrealised_pnl: parse_optional_signed_money(
            obj.get("unrealisedPnl"),
            &quote_ccy,
            "unrealised_pnl",
        )?,
        leverage: parse_optional_positive_decimal(obj.get("leverage"), "leverage")?,
        liq_price: parse_optional_positive_price(obj.get("liqPrice"), &quote_ccy, "liq_price")?,
        margin_mode: account_margin_mode,
        updated_at_ms: parse_optional_non_negative_i64(obj.get("updatedTime"), "updated_time")?,
        observed_at,
    }))
}

pub(crate) fn parse_exposure_positions_page(
    env: &BybitEnvelope,
    category: &str,
    settle_coin: Option<&str>,
    observed_at: UtcInstant,
) -> Observed<Page<BybitExposurePosition>> {
    if let Err(reason) = verify_category(env, category) {
        return Observed::Unknown { reason };
    }
    let Some(rows) = env.result.get("list").and_then(Value::as_array) else {
        return Observed::Unknown {
            reason: "bybit_exposure_positions_missing_list".to_owned(),
        };
    };
    let next_cursor = match extract_next_page_cursor(&env.result) {
        Ok(cursor) => cursor,
        Err(reason) => return Observed::Unknown { reason },
    };
    let mut items = Vec::new();
    for row in rows {
        match parse_exposure_position_row(row, category, settle_coin) {
            Ok(Some(pos)) => items.push(pos),
            Ok(None) => {}
            Err(reason) => return Observed::Unknown { reason },
        }
    }
    Observed::Known(Page {
        items,
        end: next_cursor.is_none(),
        next_cursor,
        observed_at,
    })
}

fn parse_exposure_position_row(
    row: &Value,
    category: &str,
    settle_coin: Option<&str>,
) -> Result<Option<BybitExposurePosition>, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "bybit_exposure_position_non_object".to_owned())?;
    let size_text = obj
        .get("size")
        .and_then(Value::as_str)
        .ok_or_else(|| "bybit_exposure_position_missing_size".to_owned())?;
    let size_dec = parse_strict_decimal(size_text)
        .filter(|v| *v >= Decimal::ZERO)
        .ok_or_else(|| "bybit_exposure_position_invalid_size".to_owned())?;
    if size_dec.is_zero() {
        return Ok(None);
    }
    let native = obj
        .get("symbol")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "bybit_exposure_position_missing_symbol".to_owned())?;
    let size = Qty::parse(&size_dec.normalize().to_string())
        .map_err(|_| "bybit_exposure_position_invalid_size".to_owned())?;
    let side = obj
        .get("side")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok(Some(BybitExposurePosition {
        category: category.to_owned(),
        settle_coin: settle_coin.map(str::to_owned),
        native_symbol: native.to_owned(),
        side,
        size,
    }))
}

pub(crate) fn parse_exposure_orders_page(
    env: &BybitEnvelope,
    category: &str,
    settle_coin: Option<&str>,
    observed_at: UtcInstant,
) -> Observed<Page<BybitExposureOrder>> {
    if let Err(reason) = verify_category(env, category) {
        return Observed::Unknown { reason };
    }
    let Some(rows) = env.result.get("list").and_then(Value::as_array) else {
        return Observed::Unknown {
            reason: "bybit_exposure_orders_missing_list".to_owned(),
        };
    };
    let next_cursor = match extract_next_page_cursor(&env.result) {
        Ok(cursor) => cursor,
        Err(reason) => return Observed::Unknown { reason },
    };
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        match parse_exposure_order_row(row, category, settle_coin) {
            Ok(order) => items.push(order),
            Err(reason) => return Observed::Unknown { reason },
        }
    }
    Observed::Known(Page {
        items,
        end: next_cursor.is_none(),
        next_cursor,
        observed_at,
    })
}

fn parse_exposure_order_row(
    row: &Value,
    category: &str,
    settle_coin: Option<&str>,
) -> Result<BybitExposureOrder, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "bybit_exposure_order_non_object".to_owned())?;
    let order_id = obj
        .get("orderId")
        .and_then(Value::as_str)
        .filter(|id| is_safe_identifier(id))
        .ok_or_else(|| "bybit_exposure_order_missing_id".to_owned())?;
    let native = obj
        .get("symbol")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "bybit_exposure_order_missing_symbol".to_owned())?;
    let order_link_id = obj
        .get("orderLinkId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let order_status = obj
        .get("orderStatus")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok(BybitExposureOrder {
        category: category.to_owned(),
        settle_coin: settle_coin.map(str::to_owned),
        order_id: order_id.to_owned(),
        order_link_id,
        native_symbol: native.to_owned(),
        order_status,
    })
}
