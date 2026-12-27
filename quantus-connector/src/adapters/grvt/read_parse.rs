//! Strict pure parsers for GRVT ticker, account balances, leverage, positions, and pending IDs.
use std::collections::BTreeSet;

use qb_types::{time::UtcInstant, Currency, Money, Observed, Price, Qty};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::grvt::{
        env::{format_grvt_decimal, unix_ns_to_utc_instant},
        read::{GrvtMarginMode, GrvtPerpPosition, GrvtPositionSide},
        read_orders_parse::{
            is_empty_grvt_order_id, parse_json_decimal, parse_optional_positive_price,
            parse_positive_unix_ns,
        },
    },
    core::{
        is_clean_text, AssetBalance, AvailableBalanceSemantics, BalanceSnapshot, Market, Product,
        Quote, Venue,
    },
};

pub(crate) fn parse_ticker_quote(
    reply: &Value,
    expected_native: &str,
    clock_now: UtcInstant,
) -> Observed<Quote> {
    let Some(row) = reply.get("result").and_then(Value::as_object) else {
        return Observed::Unknown {
            reason: "grvt_ticker_missing_result".to_owned(),
        };
    };
    if let Some(inst) = row.get("instrument").and_then(Value::as_str) {
        if inst != expected_native {
            return Observed::Unknown {
                reason: "grvt_ticker_instrument_mismatch".to_owned(),
            };
        }
    }
    let Some(last_dec) = parse_json_decimal(row.get("last_price")).filter(|d| *d > Decimal::ZERO)
    else {
        return Observed::Unknown {
            reason: "grvt_ticker_invalid_last_price".to_owned(),
        };
    };
    let Some(event_ns) = parse_positive_unix_ns(row.get("event_time")) else {
        return Observed::Unknown {
            reason: "grvt_ticker_missing_or_invalid_event_time".to_owned(),
        };
    };
    let Some(observed_at) = unix_ns_to_utc_instant(clock_now, event_ns) else {
        return Observed::Unknown {
            reason: "grvt_ticker_event_time_out_of_range".to_owned(),
        };
    };
    let Ok(usdt) = Currency::new("USDT") else {
        return Observed::Unknown {
            reason: "grvt_ticker_currency_error".to_owned(),
        };
    };
    let Ok(price) = Price::parse(&format_grvt_decimal(last_dec), usdt) else {
        return Observed::Unknown {
            reason: "grvt_ticker_invalid_last_price".to_owned(),
        };
    };
    Observed::Known(Quote {
        provider: Venue::Grvt,
        market: Market::Crypto,
        product: Product::Linear,
        symbol: expected_native.to_owned(),
        price,
        observed_at,
    })
}

pub(crate) fn parse_account_summary_balances(
    reply: &Value,
    expected_sub: &str,
    observed_at: UtcInstant,
) -> Observed<BalanceSnapshot> {
    let Some(summary) = reply.get("result").and_then(Value::as_object) else {
        return Observed::Unknown {
            reason: "grvt_balance_missing_result".to_owned(),
        };
    };
    if let Some(sub) = summary.get("sub_account_id").and_then(Value::as_str) {
        if sub != expected_sub {
            return Observed::Unknown {
                reason: "grvt_balance_sub_account_mismatch".to_owned(),
            };
        }
    }
    let Some(rows) = summary.get("spot_balances").and_then(Value::as_array) else {
        return Observed::Unknown {
            reason: "grvt_balance_missing_spot_balances".to_owned(),
        };
    };
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        match parse_spot_balance_entry(row) {
            Ok(entry) => entries.push(entry),
            Err(reason) => return Observed::Unknown { reason },
        }
    }
    Observed::Known(BalanceSnapshot {
        provider: Venue::Grvt,
        market: Market::Crypto,
        product: Product::Linear,
        entries,
        available_semantics: AvailableBalanceSemantics::ExchangeFreeNotSettlementGuaranteed,
        observed_at,
    })
}

fn parse_spot_balance_entry(row: &Value) -> Result<AssetBalance, String> {
    let obj = row
        .as_object()
        .ok_or_else(|| "grvt_balance_row_not_object".to_owned())?;
    let ccy_raw = obj
        .get("currency")
        .and_then(Value::as_str)
        .filter(|s| is_clean_text(s))
        .ok_or_else(|| "grvt_balance_invalid_currency".to_owned())?;
    let asset = Currency::new(ccy_raw.to_ascii_uppercase())
        .map_err(|_| "grvt_balance_invalid_currency".to_owned())?;
    let total = parse_json_decimal(obj.get("balance"))
        .filter(|d| *d >= Decimal::ZERO)
        .ok_or_else(|| "grvt_balance_invalid_total".to_owned())?;
    let free_val = obj
        .get("available_to_transfer")
        .or_else(|| obj.get("available"));
    let free_dec = parse_json_decimal(free_val)
        .filter(|d| *d >= Decimal::ZERO && *d <= total)
        .ok_or_else(|| "grvt_balance_invalid_free".to_owned())?;
    let locked_dec = total
        .checked_sub(free_dec)
        .ok_or_else(|| "grvt_balance_locked_underflow".to_owned())?;
    let free = Money::parse(&format_grvt_decimal(free_dec), asset.clone())
        .map_err(|_| "grvt_balance_invalid_free".to_owned())?;
    let locked = Money::parse(&format_grvt_decimal(locked_dec), asset.clone())
        .map_err(|_| "grvt_balance_invalid_locked".to_owned())?;
    Ok(AssetBalance {
        asset,
        free,
        locked,
    })
}

pub(crate) fn parse_leverage_row(
    reply: &Value,
    expected_native: &str,
) -> Result<(u32, Option<Decimal>, GrvtMarginMode), String> {
    let rows = reply
        .get("results")
        .or_else(|| reply.get("result"))
        .and_then(Value::as_array)
        .ok_or_else(|| "grvt_leverage_rows_unknown".to_owned())?;
    let matches: Vec<&Map<String, Value>> = rows
        .iter()
        .filter_map(Value::as_object)
        .filter(|r| r.get("instrument").and_then(Value::as_str) == Some(expected_native))
        .collect();
    let [row] = matches.as_slice() else {
        return Err("grvt_leverage_row_ambiguous_or_missing".to_owned());
    };
    let lev_dec = parse_json_decimal(row.get("leverage"))
        .filter(|d| *d >= Decimal::ONE && *d == d.trunc())
        .ok_or_else(|| "grvt_leverage_non_integer_or_invalid".to_owned())?;
    let leverage = format_grvt_decimal(lev_dec)
        .parse::<u32>()
        .map_err(|_| "grvt_leverage_out_of_range".to_owned())?;
    let margin = parse_margin_mode(row.get("margin_type").and_then(Value::as_str))?;
    let max_leverage = match row.get("max_leverage") {
        None | Some(Value::Null) => None,
        Some(raw) => Some(
            parse_json_decimal(Some(raw))
                .filter(|d| *d >= Decimal::ONE)
                .ok_or_else(|| "grvt_max_leverage_invalid".to_owned())?,
        ),
    };
    Ok((leverage, max_leverage, margin))
}

pub(crate) fn parse_perp_positions(
    reply: &Value,
    expected_native: &str,
    expected_margin: GrvtMarginMode,
) -> Result<Option<GrvtPerpPosition>, String> {
    let rows = reply
        .get("result")
        .and_then(Value::as_array)
        .ok_or_else(|| "grvt_positions_unknown".to_owned())?;
    let mut active = Vec::new();
    for raw in rows {
        let obj = raw
            .as_object()
            .ok_or_else(|| "grvt_position_row_not_object".to_owned())?;
        if obj.get("instrument").and_then(Value::as_str) != Some(expected_native) {
            continue;
        }
        let size = parse_json_decimal(obj.get("size"))
            .ok_or_else(|| "grvt_position_size_unknown".to_owned())?;
        if !size.is_zero() {
            active.push((obj, size));
        }
    }
    if active.len() > 1 {
        return Err("grvt_position_ambiguous".to_owned());
    }
    let Some((pos, signed_size)) = active.into_iter().next() else {
        return Ok(None);
    };
    let pos_margin = match pos.get("margin_type").and_then(Value::as_str) {
        Some(raw) => parse_margin_mode(Some(raw))?,
        None => expected_margin,
    };
    if pos_margin != expected_margin {
        return Err("grvt_position_margin_mismatch".to_owned());
    }
    let side = if signed_size.is_sign_positive() {
        GrvtPositionSide::Long
    } else {
        GrvtPositionSide::Short
    };
    let usdt = Currency::new("USDT").map_err(|_| "grvt_currency_error".to_owned())?;
    let qty = Qty::parse(&format_grvt_decimal(signed_size.abs()))
        .map_err(|_| "grvt_position_size_unknown".to_owned())?;
    Ok(Some(GrvtPerpPosition {
        instrument: expected_native.to_owned(),
        side,
        size: qty,
        margin_mode: pos_margin,
        entry_price: parse_optional_positive_price(pos.get("entry_price"), &usdt)?,
        liquidation_price: parse_optional_positive_price(pos.get("est_liquidation_price"), &usdt)?,
    }))
}

pub(crate) fn parse_perp_pending_ids(
    reply: &Value,
    expected_native: &str,
) -> Result<Vec<String>, String> {
    let rows = reply
        .get("result")
        .and_then(Value::as_array)
        .ok_or_else(|| "grvt_open_orders_unknown".to_owned())?;
    let mut seen = BTreeSet::new();
    for raw in rows {
        let obj = raw
            .as_object()
            .ok_or_else(|| "grvt_open_order_row_not_object".to_owned())?;
        let legs = obj
            .get("legs")
            .and_then(Value::as_array)
            .ok_or_else(|| "grvt_pending_order_missing_legs".to_owned())?;
        let [leg] = legs.as_slice() else {
            return Err("grvt_pending_order_ambiguous_legs".to_owned());
        };
        if leg.get("instrument").and_then(Value::as_str) != Some(expected_native) {
            return Err("grvt_pending_order_instrument_mismatch".to_owned());
        }
        let oid = obj.get("order_id").and_then(Value::as_str);
        if is_empty_grvt_order_id(oid) {
            return Err("grvt_pending_order_missing_id".to_owned());
        }
        let Some(id_str) = oid.filter(|s| is_clean_text(s)) else {
            return Err("grvt_pending_order_invalid_id".to_owned());
        };
        if !seen.insert(id_str.to_owned()) {
            return Err("grvt_pending_orders_duplicate_id".to_owned());
        }
    }
    Ok(seen.into_iter().collect())
}

fn parse_margin_mode(raw: Option<&str>) -> Result<GrvtMarginMode, String> {
    match raw {
        Some("ISOLATED") => Ok(GrvtMarginMode::Isolated),
        Some("CROSS") => Ok(GrvtMarginMode::Cross),
        _ => Err("grvt_margin_type_unknown".to_owned()),
    }
}
