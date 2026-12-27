//! Strict parsers for Binance Linear `/fapi/v2/positionRisk` and `/fapi/v1/premiumIndex`.
use qb_types::{time::UtcInstant, Currency, Observed, Qty};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    adapters::binance::{
        read_parse_helpers::{
            ms_to_utc_instant, parse_optional_non_negative_i64, parse_optional_position_side,
            parse_optional_positive_decimal, parse_optional_positive_price,
            parse_optional_signed_money, parse_required_positive_i64, required_non_empty_str,
        },
        types::{
            format_plain_decimal, from_native_symbol, BinanceFundingRate, BinanceMarginType,
            BinancePositionDirection, BinancePositionSide, BinancePositionSnapshot,
            ParsedBinanceSymbol,
        },
    },
    core::{parse_strict_decimal, Product},
};

pub(crate) fn parse_positions(
    payload: &Value,
    filter_native: Option<&str>,
    observed_at: UtcInstant,
) -> Observed<Vec<BinancePositionSnapshot>> {
    match parse_positions_inner(payload, filter_native, observed_at) {
        Ok(rows) => Observed::Known(rows),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_positions_inner(
    payload: &Value,
    filter_native: Option<&str>,
    observed_at: UtcInstant,
) -> Result<Vec<BinancePositionSnapshot>, String> {
    let rows = payload
        .as_array()
        .ok_or_else(|| "binance_positions_expected_array".to_owned())?;
    let mut positions = Vec::new();
    for row in rows {
        if let Some(pos) = parse_single_position(row, filter_native, observed_at)? {
            // One row per symbol and position side; a repeat would double the reported exposure.
            let repeated = positions.iter().any(|seen: &BinancePositionSnapshot| {
                seen.native_symbol == pos.native_symbol && seen.position_side == pos.position_side
            });
            if repeated {
                return Err("binance_positions_duplicate_row".to_owned());
            }
            positions.push(pos);
        }
    }
    Ok(positions)
}

fn parse_single_position(
    row: &Value,
    filter_native: Option<&str>,
    observed_at: UtcInstant,
) -> Result<Option<BinancePositionSnapshot>, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "binance_position_non_object_row".to_owned())?;
    let native = required_non_empty_str(obj, "symbol", "binance_position_missing_symbol")?;
    if filter_native.is_some_and(|wanted| native != wanted) {
        return Err("binance_position_symbol_mismatch".to_owned());
    }
    let amt_str = obj
        .get("positionAmt")
        .and_then(Value::as_str)
        .ok_or_else(|| "binance_position_missing_amt".to_owned())?;
    let amt =
        parse_strict_decimal(amt_str).ok_or_else(|| "binance_position_invalid_amt".to_owned())?;
    if amt.is_zero() {
        return Ok(None);
    }
    let (canonical, quote_ccy) = from_native_symbol(Product::Linear, native)
        .ok_or_else(|| "binance_position_invalid_symbol".to_owned())?;
    let direction = if amt > Decimal::ZERO {
        BinancePositionDirection::Long
    } else {
        BinancePositionDirection::Short
    };
    let position_side = parse_optional_position_side(obj.get("positionSide"))?;
    let contradicts = match position_side {
        Some(BinancePositionSide::Long) => direction == BinancePositionDirection::Short,
        Some(BinancePositionSide::Short) => direction == BinancePositionDirection::Long,
        Some(BinancePositionSide::Both) | None => false,
    };
    if contradicts {
        return Err("binance_position_side_sign_mismatch".to_owned());
    }
    let size = Qty::parse(&format_plain_decimal(amt.abs()))
        .map_err(|_| "binance_position_invalid_size".to_owned())?;
    let margin_type = match obj.get("marginType").and_then(Value::as_str) {
        Some(raw) if raw.eq_ignore_ascii_case("isolated") => Some(BinanceMarginType::Isolated),
        Some(raw) if raw.eq_ignore_ascii_case("cross") || raw.eq_ignore_ascii_case("crossed") => {
            Some(BinanceMarginType::Cross)
        }
        None => None,
        Some(_) => return Err("binance_position_invalid_margin_type".to_owned()),
    };
    Ok(Some(BinancePositionSnapshot {
        symbol: canonical,
        native_symbol: native.to_owned(),
        direction,
        position_side,
        size,
        entry_price: parse_optional_positive_price(
            obj.get("entryPrice"),
            &quote_ccy,
            "entry_price",
        )?,
        unrealized_pnl: parse_optional_signed_money(
            obj.get("unRealizedProfit"),
            &quote_ccy,
            "unrealized_pnl",
        )?,
        leverage: parse_optional_positive_decimal(obj.get("leverage"), "leverage")?,
        liquidation_price: parse_optional_positive_price(
            obj.get("liquidationPrice"),
            &quote_ccy,
            "liquidation_price",
        )?,
        margin_type,
        updated_at_ms: parse_optional_non_negative_i64(obj.get("updateTime"), "update_time")?,
        observed_at,
    }))
}

pub(crate) fn parse_funding_rate(
    payload: &Value,
    parsed: &ParsedBinanceSymbol,
    reference: UtcInstant,
) -> Observed<BinanceFundingRate> {
    match parse_funding_rate_inner(payload, parsed, reference) {
        Ok(rate) => Observed::Known(rate),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_funding_rate_inner(
    payload: &Value,
    parsed: &ParsedBinanceSymbol,
    reference: UtcInstant,
) -> Result<BinanceFundingRate, String> {
    let obj = payload
        .as_object()
        .ok_or_else(|| "binance_funding_not_object".to_owned())?;
    let native = required_non_empty_str(obj, "symbol", "binance_funding_missing_symbol")?;
    if native != parsed.native {
        return Err("binance_funding_symbol_mismatch".to_owned());
    }
    let rate_str = obj
        .get("lastFundingRate")
        .and_then(Value::as_str)
        .ok_or_else(|| "binance_funding_missing_rate".to_owned())?;
    let last_funding_rate =
        parse_strict_decimal(rate_str).ok_or_else(|| "binance_funding_invalid_rate".to_owned())?;
    let next_funding_time_ms = parse_required_positive_i64(obj.get("nextFundingTime"))
        .ok_or_else(|| "binance_funding_invalid_next_time".to_owned())?;
    let time_ms = parse_required_positive_i64(obj.get("time"))
        .ok_or_else(|| "binance_funding_invalid_time".to_owned())?;
    let observed_at = ms_to_utc_instant(reference, time_ms)
        .ok_or_else(|| "binance_funding_invalid_time".to_owned())?;
    let quote_ccy =
        Currency::new(&parsed.quote).map_err(|_| "binance_funding_invalid_currency".to_owned())?;
    Ok(BinanceFundingRate {
        symbol: parsed.canonical.clone(),
        native_symbol: parsed.native.clone(),
        last_funding_rate,
        mark_price: parse_optional_positive_price(obj.get("markPrice"), &quote_ccy, "mark_price")?,
        index_price: parse_optional_positive_price(
            obj.get("indexPrice"),
            &quote_ccy,
            "index_price",
        )?,
        next_funding_time_ms,
        interval_hours: 8,
        observed_at,
    })
}
