//! Strict parsers for Bitget V2/V3 balances, linear positions, and leverage snapshots.
use qb_types::{time::UtcInstant, Currency, Money, Observed, Qty};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    adapters::bitget::{
        errors::{sanitize_bitget_text, BitgetEnvelope},
        read_parse::{
            first_data_object, parse_non_negative_decimal_or_zero, parse_optional_i64,
            parse_optional_money, parse_optional_positive_decimal, parse_optional_positive_price,
            parse_value_decimal, required_non_empty,
        },
        types::{
            bitget_format_plain_decimal, from_native_symbol, BitgetLeverageSnapshot,
            BitgetMarginMode, BitgetPositionSide, BitgetPositionSnapshot, ParsedBitgetSymbol,
        },
    },
    core::{AssetBalance, AvailableBalanceSemantics, BalanceSnapshot, Market, Product, Venue},
};

pub(crate) fn parse_balances_spot_v2(
    env: &BitgetEnvelope,
    observed_at: UtcInstant,
) -> Observed<BalanceSnapshot> {
    let Some(rows) = env.data.as_array() else {
        return Observed::Unknown {
            reason: "bitget_balance_missing_array".to_owned(),
        };
    };
    parse_balance_rows(rows, Product::Spot, "coin", true, observed_at)
}

pub(crate) fn parse_balances_linear_v2(
    env: &BitgetEnvelope,
    observed_at: UtcInstant,
) -> Observed<BalanceSnapshot> {
    let Some(rows) = env.data.as_array() else {
        return Observed::Unknown {
            reason: "bitget_balance_missing_array".to_owned(),
        };
    };
    parse_balance_rows(rows, Product::Linear, "marginCoin", false, observed_at)
}

pub(crate) fn parse_balances_uta_v3(
    env: &BitgetEnvelope,
    product: Product,
    observed_at: UtcInstant,
) -> Observed<BalanceSnapshot> {
    let Some(rows) = first_data_object(&env.data)
        .and_then(|obj| obj.get("assets"))
        .and_then(Value::as_array)
    else {
        return Observed::Unknown {
            reason: "bitget_uta_balance_missing_assets".to_owned(),
        };
    };
    // Without `available` a funded row would look like a zero balance and be dropped.
    let lacks_available = |row: &Value| match row.get("available") {
        None | Some(Value::Null) => true,
        Some(value) => value.as_str().is_some_and(|text| text.trim().is_empty()),
    };
    if rows
        .iter()
        .any(|row| row.is_object() && lacks_available(row))
    {
        return Observed::Unknown {
            reason: "bitget_uta_balance_missing_available".to_owned(),
        };
    }
    parse_balance_rows(rows, product, "coin", false, observed_at)
}

fn parse_balance_rows(
    rows: &[Value],
    product: Product,
    coin_key: &str,
    add_frozen: bool,
    observed_at: UtcInstant,
) -> Observed<BalanceSnapshot> {
    let mut entries: Vec<AssetBalance> = Vec::new();
    let mut seen_coins: Vec<String> = Vec::new();
    for row in rows {
        match parse_single_balance_row(row, coin_key, add_frozen) {
            Ok(Some(entry)) => entries.push(entry),
            Ok(None) => {}
            Err(reason) => return Observed::Unknown { reason },
        }
        // Zero rows are dropped from `entries` but still count as a repeated coin.
        let Some(coin) = row_coin(row, coin_key).map(str::to_ascii_uppercase) else {
            continue;
        };
        if seen_coins.contains(&coin) {
            return Observed::Unknown {
                reason: "bitget_balance_duplicate_asset".to_owned(),
            };
        }
        seen_coins.push(coin);
    }
    Observed::Known(BalanceSnapshot {
        provider: Venue::Bitget,
        market: Market::Crypto,
        product,
        entries,
        available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
        observed_at,
    })
}

fn row_coin<'a>(row: &'a Value, coin_key: &str) -> Option<&'a str> {
    row.get(coin_key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|coin| !coin.is_empty())
}

fn parse_single_balance_row(
    row: &Value,
    coin_key: &str,
    add_frozen: bool,
) -> Result<Option<AssetBalance>, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "bitget_balance_row_non_object".to_owned())?;
    let free_dec = parse_non_negative_decimal_or_zero(obj.get("available"))
        .map_err(|()| "bitget_balance_invalid_available".to_owned())?;
    let locked_base = parse_non_negative_decimal_or_zero(obj.get("locked"))
        .map_err(|()| "bitget_balance_invalid_locked".to_owned())?;
    let frozen_dec = if add_frozen {
        parse_non_negative_decimal_or_zero(obj.get("frozen"))
            .map_err(|()| "bitget_balance_invalid_frozen".to_owned())?
    } else {
        Decimal::ZERO
    };
    let locked_dec = locked_base
        .checked_add(frozen_dec)
        .ok_or_else(|| "bitget_balance_locked_overflow".to_owned())?;
    if free_dec.is_zero() && locked_dec.is_zero() {
        return Ok(None);
    }
    let coin = row_coin(row, coin_key).ok_or_else(|| "bitget_balance_missing_asset".to_owned())?;
    let asset = Currency::new(coin).map_err(|_| "bitget_balance_invalid_asset".to_owned())?;
    let free = Money::parse(&bitget_format_plain_decimal(free_dec), asset.clone())
        .map_err(|_| "bitget_balance_invalid_available".to_owned())?;
    let locked = Money::parse(&bitget_format_plain_decimal(locked_dec), asset.clone())
        .map_err(|_| "bitget_balance_invalid_locked".to_owned())?;
    Ok(Some(AssetBalance {
        asset,
        free,
        locked,
    }))
}

pub(crate) fn parse_positions_v2(
    env: &BitgetEnvelope,
    demo: bool,
    filter_canonical: Option<&str>,
    observed_at: UtcInstant,
) -> Observed<Vec<BitgetPositionSnapshot>> {
    let Some(rows) = env.data.as_array() else {
        return Observed::Unknown {
            reason: "bitget_positions_missing_array".to_owned(),
        };
    };
    parse_position_rows(rows, demo, false, filter_canonical, observed_at)
}

pub(crate) fn parse_positions_v3(
    env: &BitgetEnvelope,
    filter_canonical: Option<&str>,
    observed_at: UtcInstant,
) -> Observed<Vec<BitgetPositionSnapshot>> {
    let Some(rows) = first_data_object(&env.data)
        .and_then(|obj| obj.get("list"))
        .and_then(Value::as_array)
    else {
        return Observed::Unknown {
            reason: "bitget_uta_positions_missing_list".to_owned(),
        };
    };
    parse_position_rows(rows, false, true, filter_canonical, observed_at)
}

fn parse_position_rows(
    rows: &[Value],
    demo: bool,
    is_v3: bool,
    filter_canonical: Option<&str>,
    observed_at: UtcInstant,
) -> Observed<Vec<BitgetPositionSnapshot>> {
    let mut out = Vec::new();
    for row in rows {
        match parse_single_position(row, demo, is_v3, observed_at) {
            Ok(Some(pos)) => {
                if filter_canonical.is_none_or(|wanted| pos.symbol == wanted) {
                    out.push(pos);
                }
            }
            Ok(None) => {}
            Err(reason) => return Observed::Unknown { reason },
        }
    }
    Observed::Known(out)
}

fn parse_single_position(
    row: &Value,
    demo: bool,
    is_v3: bool,
    observed_at: UtcInstant,
) -> Result<Option<BitgetPositionSnapshot>, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "bitget_position_non_object".to_owned())?;
    let total = parse_value_decimal(obj.get("total"))
        .ok_or_else(|| "bitget_position_invalid_total".to_owned())?;
    if total.is_zero() {
        return Ok(None);
    }
    let native = required_non_empty(obj, "symbol", "bitget_position_missing_symbol")?;
    let (canonical, quote_ccy) = from_native_symbol(Product::Linear, demo, &native)
        .ok_or_else(|| "bitget_position_invalid_symbol".to_owned())?;
    let side_key = if is_v3 { "posSide" } else { "holdSide" };
    let side = parse_position_side(obj.get(side_key), total)?;
    let size = Qty::parse(&bitget_format_plain_decimal(total.abs()))
        .map_err(|_| "bitget_position_invalid_total".to_owned())?;
    let avg_key = if is_v3 { "avgPrice" } else { "openPriceAvg" };
    let pnl_key = if is_v3 {
        "unrealisedPnl"
    } else {
        "unrealizedPL"
    };
    let ts_key = if is_v3 { "createdTime" } else { "cTime" };
    let entry_price = parse_optional_positive_price(obj.get(avg_key), &quote_ccy)?;
    let unrealized_pnl = parse_optional_money(obj.get(pnl_key), &quote_ccy)?;
    let leverage = parse_optional_positive_decimal(obj.get("leverage"))?;
    let liquidation_price = parse_optional_positive_price(obj.get("liquidationPrice"), &quote_ccy)?;
    let margin_mode = obj
        .get("marginMode")
        .and_then(Value::as_str)
        .and_then(BitgetMarginMode::parse_wire);
    let margin_coin = obj
        .get("marginCoin")
        .and_then(Value::as_str)
        .and_then(|coin| Currency::new(coin.trim()).ok());
    // Lenient on purpose: a bad value must not hide the position from exits. The equity helper
    // refuses `None`.
    let position_balance = match &margin_coin {
        Some(coin) if is_v3 => parse_optional_money(obj.get("positionBalance"), coin)
            .ok()
            .flatten()
            .filter(|balance| !balance.is_negative()),
        Some(_) | None => None,
    };
    let created_at_ms = parse_optional_i64(obj.get(ts_key)).unwrap_or(0);
    Ok(Some(BitgetPositionSnapshot {
        symbol: canonical,
        native_symbol: native,
        side,
        size,
        entry_price,
        unrealized_pnl,
        leverage,
        liquidation_price,
        margin_mode,
        margin_coin,
        position_balance,
        created_at_ms,
        observed_at,
    }))
}

/// Direction from the exchange's side field, or from a negative size when the field is absent.
/// A positive size without a known side could be a short, so it is an error, never a long.
fn parse_position_side(raw: Option<&Value>, total: Decimal) -> Result<BitgetPositionSide, String> {
    let text = match raw {
        None | Some(Value::Null) => String::new(),
        Some(value) => value
            .as_str()
            .map(|side| side.trim().to_ascii_lowercase())
            .ok_or_else(|| "bitget_position_invalid_side".to_owned())?,
    };
    match text.as_str() {
        "long" if total > Decimal::ZERO => Ok(BitgetPositionSide::Long),
        "short" => Ok(BitgetPositionSide::Short),
        "" if total < Decimal::ZERO => Ok(BitgetPositionSide::Short),
        _ => Err("bitget_position_invalid_side".to_owned()),
    }
}

pub(crate) fn parse_leverage_snapshot(
    env: &BitgetEnvelope,
    parsed: &ParsedBitgetSymbol,
    requested_mode: BitgetMarginMode,
    observed_at: UtcInstant,
) -> Observed<BitgetLeverageSnapshot> {
    let Some(obj) = first_data_object(&env.data) else {
        return Observed::Unknown {
            reason: "bitget_leverage_incomplete_snapshot".to_owned(),
        };
    };
    let raw_mode = obj
        .get("marginMode")
        .and_then(Value::as_str)
        .map(|s| sanitize_bitget_text(s, 32).to_ascii_lowercase())
        .unwrap_or_default();
    let margin_mode = BitgetMarginMode::parse_wire(&raw_mode);
    let crossed = parse_optional_positive_decimal(obj.get("crossedMarginLeverage"))
        .ok()
        .flatten();
    let iso_long = parse_optional_positive_decimal(obj.get("isolatedLongLever"))
        .ok()
        .flatten();
    let iso_short = parse_optional_positive_decimal(obj.get("isolatedShortLever"))
        .ok()
        .flatten();
    let leverage = match requested_mode {
        BitgetMarginMode::Crossed => crossed,
        BitgetMarginMode::Isolated => match (iso_long, iso_short) {
            (Some(lo), Some(sh)) if lo == sh => Some(lo),
            _ => None,
        },
    };
    Observed::Known(BitgetLeverageSnapshot {
        symbol: parsed.canonical.clone(),
        native_symbol: parsed.native.clone(),
        raw_margin_mode: raw_mode,
        margin_mode,
        requested_mode,
        leverage,
        crossed_margin_leverage: crossed,
        isolated_long_leverage: iso_long,
        isolated_short_leverage: iso_short,
        observed_at,
    })
}
