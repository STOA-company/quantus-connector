//! Strict JSON primitive and Decimal field parsers for Hyperliquid `/info` DTOs.
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    adapters::hyperliquid::{
        env::hl_normalize_cloid, errors::HlError, order_plan::HlMarginMode,
        read_types::HlOrderStatusState,
    },
    core::parse_strict_decimal,
    order::OrderSide,
};

pub(crate) fn parse_hl_side(raw: &str) -> Result<OrderSide, HlError> {
    match raw {
        "B" | "b" => Ok(OrderSide::Buy),
        "A" | "a" => Ok(OrderSide::Sell),
        _ => Err(HlError::parse("hl_invalid_side")),
    }
}

pub(crate) fn parse_order_state(raw: &str) -> HlOrderStatusState {
    match raw {
        "open" => HlOrderStatusState::Open,
        "filled" => HlOrderStatusState::Filled,
        "canceled"
        | "cancelled"
        | "selfTradeCanceled"
        | "siblingFilledCanceled"
        | "delistedCanceled"
        | "liquidatedCanceled"
        | "scheduledCancel"
        | "openInterestCapCanceled"
        | "positionFlipAtIocCancel"
        | "reduceOnlyCanceled"
        | "vaultWithdrawalCanceled" => HlOrderStatusState::Canceled,
        "rejected"
        | "tickRejected"
        | "perpMarginRejected"
        | "minTradeNtlRejected"
        | "badAloPxRejected"
        | "iocCancelRejected"
        | "reduceOnlyRejected"
        | "badTriggerPxRejected"
        | "marketOrderNoLiquidityRejected"
        | "positionIncreaseAtOpenInterestCapRejected"
        | "positionFlipAtOpenInterestCapRejected"
        | "tooAggressiveAtOpenInterestCapRejected"
        | "openInterestIncreaseRejected"
        | "insufficientSpotBalanceRejected"
        | "oracleRejected" => HlOrderStatusState::Rejected,
        "triggered" => HlOrderStatusState::Triggered,
        "marginCanceled" => HlOrderStatusState::MarginCanceled,
        _ => HlOrderStatusState::Other,
    }
}

/// Margin mode of a `leverage` object. Anything but an explicit `isolated` or `cross` is an error:
/// an unknown mode must never pass as isolated.
pub(crate) fn parse_margin_mode(leverage: &Value) -> Result<HlMarginMode, HlError> {
    match leverage.get("type").and_then(Value::as_str) {
        Some("isolated") => Ok(HlMarginMode::Isolated),
        Some("cross") => Ok(HlMarginMode::Cross),
        _ => Err(HlError::parse("hl_unrecognized_leverage_type")),
    }
}

/// Optional exact-decimal field: missing/`null` is `None`; a present value must parse (an empty
/// string is malformed, not "missing").
pub(crate) fn opt_dec_present(obj: &Value, key: &str) -> Result<Option<Decimal>, HlError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => parse_strict_decimal(s)
            .map(Some)
            .ok_or_else(|| HlError::parse(format!("hl_invalid_opt_dec_{key}"))),
        Some(_) => Err(HlError::parse(format!("hl_invalid_opt_dec_type_{key}"))),
    }
}

pub(crate) fn req_str<'a>(obj: &'a Value, key: &str) -> Result<&'a str, HlError> {
    obj.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| HlError::parse(format!("hl_missing_str_{key}")))
}

pub(crate) fn req_dec(obj: &Value, key: &str) -> Result<Decimal, HlError> {
    let s = req_str(obj, key)?;
    parse_strict_decimal(s).ok_or_else(|| HlError::parse(format!("hl_invalid_dec_{key}")))
}

pub(crate) fn req_pos_dec(obj: &Value, key: &str) -> Result<Decimal, HlError> {
    let v = req_dec(obj, key)?;
    if v <= Decimal::ZERO {
        return Err(HlError::parse(format!("hl_non_positive_{key}")));
    }
    Ok(v)
}

pub(crate) fn req_nonneg_dec(obj: &Value, key: &str) -> Result<Decimal, HlError> {
    let v = req_dec(obj, key)?;
    if v < Decimal::ZERO {
        return Err(HlError::parse(format!("hl_negative_{key}")));
    }
    Ok(v)
}

pub(crate) fn opt_dec(obj: &Value, key: &str) -> Result<Option<Decimal>, HlError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) => parse_strict_decimal(s)
            .map(Some)
            .ok_or_else(|| HlError::parse(format!("hl_invalid_opt_dec_{key}"))),
        Some(_) => Err(HlError::parse(format!("hl_invalid_opt_dec_type_{key}"))),
    }
}

pub(crate) fn opt_pos_dec(obj: &Value, key: &str) -> Result<Option<Decimal>, HlError> {
    match opt_dec(obj, key)? {
        None => Ok(None),
        Some(v) if v <= Decimal::ZERO => Err(HlError::parse(format!("hl_non_positive_{key}"))),
        Some(v) => Ok(Some(v)),
    }
}

pub(crate) fn opt_nonneg_dec(obj: &Value, key: &str) -> Result<Option<Decimal>, HlError> {
    match opt_dec(obj, key)? {
        None => Ok(None),
        Some(v) if v < Decimal::ZERO => Err(HlError::parse(format!("hl_negative_{key}"))),
        Some(v) => Ok(Some(v)),
    }
}

pub(crate) fn opt_cloid(obj: &Value, key: &str) -> Result<Option<String>, HlError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.is_empty() => Ok(None),
        Some(Value::String(s)) => hl_normalize_cloid(s).map(Some),
        Some(_) => Err(HlError::parse(format!("hl_invalid_cloid_type_{key}"))),
    }
}

pub(crate) fn req_u64(obj: &Value, key: &str) -> Result<u64, HlError> {
    obj.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| HlError::parse(format!("hl_missing_u64_{key}")))
}

pub(crate) fn req_u32(obj: &Value, key: &str) -> Result<u32, HlError> {
    let val = req_u64(obj, key)?;
    u32::try_from(val).map_err(|_| HlError::parse(format!("hl_u32_overflow_{key}")))
}
