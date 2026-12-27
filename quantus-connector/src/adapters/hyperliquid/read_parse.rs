//! Pure strict-Decimal JSON parsers for Hyperliquid `/info` endpoint responses.
use std::collections::BTreeSet;

use qb_types::time::UtcInstant;
use rust_decimal::Decimal;
use serde_json::Value;

pub use crate::adapters::hyperliquid::read_parse_exec::hl_parse_order_status;
pub use crate::adapters::hyperliquid::read_parse_exec::hl_parse_user_fills;
use crate::adapters::hyperliquid::{
    account::HL_MAX_PERP_ASSET_INDEX,
    env::{hl_normalize_coin, HlEnv},
    errors::HlError,
    order_plan::HlMarginMode,
    precision::{hl_validate_sz_decimals, HlInstrumentSpec},
    read_parse_prim::{
        opt_cloid, opt_dec, opt_pos_dec, parse_hl_side, parse_margin_mode, req_dec, req_nonneg_dec,
        req_pos_dec, req_str, req_u32, req_u64,
    },
    read_types::{
        HlAssetCtx, HlClearinghouseState, HlL2Book, HlL2Level, HlMarginSummary, HlOpenOrder,
        HlPosition, HlUniverseEntry, HlUniverseSnapshot,
    },
};

/// Parses `POST /info {"type": "metaAndAssetCtxs"}` JSON into typed universe + asset contexts.
///
/// Coin names are compared after the same normalization the planner uses (trim, case, `-PERP`
/// style suffixes); two universe rows with the same normalized coin are rejected, because a quote
/// for that coin would be ambiguous. Delisted rows keep their original array position.
pub fn hl_parse_meta_and_asset_ctxs(
    env: HlEnv,
    raw: &Value,
    observed_at: UtcInstant,
) -> Result<HlUniverseSnapshot, HlError> {
    let arr = raw
        .as_array()
        .filter(|a| a.len() >= 2)
        .ok_or_else(|| HlError::parse("hl_meta_expected_pair_array"))?;
    let universe = arr
        .first()
        .and_then(|m| m.get("universe"))
        .and_then(Value::as_array)
        .ok_or_else(|| HlError::parse("hl_meta_missing_universe"))?;
    let ctxs = arr
        .get(1)
        .and_then(Value::as_array)
        .ok_or_else(|| HlError::parse("hl_meta_missing_asset_ctxs"))?;
    if universe.len() != ctxs.len() {
        return Err(HlError::parse("hl_meta_universe_ctx_len_mismatch"));
    }
    let mut entries = Vec::with_capacity(universe.len());
    let mut seen_coins = BTreeSet::new();
    for (idx, (u_val, c_val)) in universe.iter().zip(ctxs.iter()).enumerate() {
        let asset_index =
            u32::try_from(idx).map_err(|_| HlError::parse("hl_meta_asset_index_overflow"))?;
        let spec = parse_instrument_spec(asset_index, u_val)?;
        if !seen_coins.insert(spec.coin.clone()) {
            return Err(HlError::parse("hl_meta_duplicate_coin"));
        }
        let is_delisted = match u_val.get("isDelisted") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(HlError::parse("hl_meta_invalid_is_delisted")),
        };
        let ctx = parse_asset_ctx(c_val)?;
        entries.push(HlUniverseEntry {
            spec,
            ctx,
            is_delisted,
        });
    }
    Ok(HlUniverseSnapshot {
        env,
        entries,
        observed_at,
    })
}

/// Parses `POST /info {"type": "clearinghouseState"}` JSON into exact-Decimal balance & positions.
pub fn hl_parse_clearinghouse_state(
    user_address: &str,
    raw: &Value,
    observed_at: UtcInstant,
) -> Result<HlClearinghouseState, HlError> {
    let margin_obj = raw
        .get("marginSummary")
        .ok_or_else(|| HlError::parse("hl_clearinghouse_missing_margin_summary"))?;
    let withdrawable = req_dec(raw, "withdrawable")?;
    let margin_summary = HlMarginSummary {
        account_value: req_dec(margin_obj, "accountValue")?,
        total_ntl_pos: req_dec(margin_obj, "totalNtlPos")?,
        total_raw_usd: req_dec(margin_obj, "totalRawUsd")?,
        total_margin_used: req_dec(margin_obj, "totalMarginUsed")?,
        withdrawable,
    };
    let pos_arr = raw
        .get("assetPositions")
        .and_then(Value::as_array)
        .ok_or_else(|| HlError::parse("hl_clearinghouse_missing_asset_positions"))?;
    let mut positions = Vec::with_capacity(pos_arr.len());
    for row in pos_arr {
        let pos_obj = row
            .get("position")
            .ok_or_else(|| HlError::parse("hl_clearinghouse_missing_position_obj"))?;
        positions.push(parse_position(pos_obj)?);
    }
    let exchange_time_ms = match raw.get("time") {
        None | Some(Value::Null) => None,
        Some(_) => Some(req_u64(raw, "time")?),
    };
    Ok(HlClearinghouseState {
        user_address: user_address.to_owned(),
        margin_summary,
        positions,
        observed_at,
        exchange_time_ms,
    })
}

/// Parses `POST /info {"type": "openOrders"}` JSON array (requiring positive price & size).
pub fn hl_parse_open_orders(raw: &Value) -> Result<Vec<HlOpenOrder>, HlError> {
    let arr = raw
        .as_array()
        .ok_or_else(|| HlError::parse("hl_open_orders_expected_array"))?;
    let mut out = Vec::with_capacity(arr.len());
    for row in arr {
        let coin = req_str(row, "coin")?.to_owned();
        let side = parse_hl_side(req_str(row, "side")?)?;
        let limit_px = req_pos_dec(row, "limitPx")?;
        let sz = req_pos_dec(row, "sz")?;
        let orig_sz = opt_pos_dec(row, "origSz")?;
        let oid = req_u64(row, "oid")?;
        let timestamp_ms = req_u64(row, "timestamp")?;
        let cloid = opt_cloid(row, "cloid")?;
        let reduce_only = row
            .get("reduceOnly")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        out.push(HlOpenOrder {
            coin,
            side,
            limit_px,
            sz,
            orig_sz,
            oid,
            timestamp_ms,
            cloid,
            reduce_only,
        });
    }
    Ok(out)
}

/// Parses `POST /info {"type": "l2Book"}` JSON, validating positive prices/sizes and book ordering.
pub fn hl_parse_l2_book(raw: &Value, observed_at: UtcInstant) -> Result<HlL2Book, HlError> {
    let coin = hl_normalize_coin(req_str(raw, "coin")?)?;
    let time_ms = req_u64(raw, "time")?;
    let levels = raw
        .get("levels")
        .and_then(Value::as_array)
        .filter(|a| a.len() >= 2)
        .ok_or_else(|| HlError::parse("hl_l2_missing_levels"))?;
    let bids = parse_l2_side(
        levels.first().ok_or_else(|| HlError::parse("hl_l2_bids"))?,
        true,
    )?;
    let asks = parse_l2_side(
        levels.get(1).ok_or_else(|| HlError::parse("hl_l2_asks"))?,
        false,
    )?;
    if let (Some(best_bid), Some(best_ask)) = (bids.first(), asks.first()) {
        if best_bid.px > best_ask.px {
            return Err(HlError::parse("hl_l2_crossed_book"));
        }
    }
    Ok(HlL2Book {
        coin,
        time_ms,
        bids,
        asks,
        observed_at,
    })
}

/// Parses `POST /info {"type": "maxBuilderFee"}` JSON integer (tenths of a basis point).
pub fn hl_parse_max_builder_fee(raw: &Value) -> Result<u32, HlError> {
    let num = raw
        .as_u64()
        .ok_or_else(|| HlError::parse("hl_max_builder_fee_expected_u64"))?;
    u32::try_from(num).map_err(|_| HlError::parse("hl_max_builder_fee_overflow"))
}

fn parse_instrument_spec(asset_index: u32, raw: &Value) -> Result<HlInstrumentSpec, HlError> {
    if asset_index >= HL_MAX_PERP_ASSET_INDEX {
        return Err(HlError::parse("hl_meta_non_perp_asset_index"));
    }
    let coin = hl_normalize_coin(req_str(raw, "name")?)?;
    let sz_decimals = req_u32(raw, "szDecimals")?;
    hl_validate_sz_decimals(sz_decimals)?;
    let max_leverage = req_u32(raw, "maxLeverage")?;
    if max_leverage == 0 {
        return Err(HlError::parse("hl_meta_zero_max_leverage"));
    }
    let only_isolated = raw
        .get("onlyIsolated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(HlInstrumentSpec {
        asset_index,
        coin,
        sz_decimals,
        max_leverage,
        only_isolated,
    })
}

fn parse_asset_ctx(raw: &Value) -> Result<HlAssetCtx, HlError> {
    Ok(HlAssetCtx {
        mark_px: req_pos_dec(raw, "markPx")?,
        mid_px: opt_pos_dec(raw, "midPx")?,
        oracle_px: opt_pos_dec(raw, "oraclePx")?,
        funding: req_dec(raw, "funding")?,
        open_interest: req_nonneg_dec(raw, "openInterest")?,
        day_ntl_vlm: req_nonneg_dec(raw, "dayNtlVlm")?,
    })
}

fn parse_position(raw: &Value) -> Result<HlPosition, HlError> {
    let coin = req_str(raw, "coin")?.to_owned();
    let szi = req_dec(raw, "szi")?;
    let entry_px = opt_pos_dec(raw, "entryPx")?;
    let position_value = req_dec(raw, "positionValue")?;
    let unrealized_pnl = req_dec(raw, "unrealizedPnl")?;
    let liquidation_px = opt_pos_dec(raw, "liquidationPx")?;
    let margin_used = opt_dec(raw, "marginUsed")?.unwrap_or(Decimal::ZERO);
    let lev_obj = raw
        .get("leverage")
        .ok_or_else(|| HlError::parse("hl_position_missing_leverage"))?;
    let leverage = req_u32(lev_obj, "value")?;
    let is_cross = parse_margin_mode(lev_obj)? == HlMarginMode::Cross;
    Ok(HlPosition {
        coin,
        szi,
        entry_px,
        position_value,
        unrealized_pnl,
        leverage,
        is_cross,
        liquidation_px,
        margin_used,
    })
}

fn parse_l2_side(raw: &Value, descending: bool) -> Result<Vec<HlL2Level>, HlError> {
    let arr = raw
        .as_array()
        .ok_or_else(|| HlError::parse("hl_l2_side_expected_array"))?;
    let mut out = Vec::with_capacity(arr.len());
    let mut prev_px: Option<Decimal> = None;
    for lvl in arr {
        let px = req_pos_dec(lvl, "px")?;
        let sz = req_pos_dec(lvl, "sz")?;
        let n = req_u64(lvl, "n")?;
        if let Some(prev) = prev_px {
            let ordered = if descending { px < prev } else { px > prev };
            if !ordered {
                return Err(HlError::parse("hl_l2_side_unordered"));
            }
        }
        prev_px = Some(px);
        out.push(HlL2Level { px, sz, n });
    }
    Ok(out)
}
