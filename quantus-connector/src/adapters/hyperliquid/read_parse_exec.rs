//! Strict parsers for Hyperliquid execution-result `/info` responses (`userFills`, `orderStatus`)
//! and the per-coin margin mode (`activeAssetData`).
//! Re-exported from [`super::read_parse`].
use qb_types::time::UtcInstant;
use serde_json::Value;

use crate::adapters::hyperliquid::{
    env::{hl_normalize_address, hl_normalize_coin, HlEnv},
    errors::HlError,
    order_evidence::HlMarginModeEvidence,
    read_parse_prim::{
        opt_cloid, opt_dec_present, opt_nonneg_dec, opt_pos_dec, parse_hl_side, parse_margin_mode,
        parse_order_state, req_dec, req_pos_dec, req_str, req_u32, req_u64,
    },
    read_types::{HlOrderLookup, HlOrderStatusSnapshot, HlOrderStatusState, HlUserFill},
};

/// Parses `POST /info {"type": "userFills" | "userFillsByTime"}` JSON array.
///
/// `feeToken` and `closedPnl` are kept as `None` when the response omits them; they are never
/// defaulted to `USDC` / `0`.
pub fn hl_parse_user_fills(raw: &Value) -> Result<Vec<HlUserFill>, HlError> {
    let arr = raw
        .as_array()
        .ok_or_else(|| HlError::parse("hl_user_fills_expected_array"))?;
    let mut out = Vec::with_capacity(arr.len());
    for row in arr {
        let coin = req_str(row, "coin")?.to_owned();
        let px = req_pos_dec(row, "px")?;
        let sz = req_pos_dec(row, "sz")?;
        let side = parse_hl_side(req_str(row, "side")?)?;
        let time_ms = req_u64(row, "time")?;
        let oid = req_u64(row, "oid")?;
        let tid = req_u64(row, "tid")?;
        if time_ms == 0 || oid == 0 || tid == 0 {
            return Err(HlError::parse("hl_user_fill_zero_identifier_or_time"));
        }
        let fee = req_dec(row, "fee")?;
        let fee_token = match row.get("feeToken") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_ascii_uppercase()),
            Some(_) => return Err(HlError::parse("hl_user_fill_invalid_fee_token")),
        };
        let crossed = match row.get("crossed") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(HlError::parse("hl_user_fill_invalid_crossed")),
        };
        let closed_pnl = opt_dec_present(row, "closedPnl")?;
        let cloid = opt_cloid(row, "cloid")?;
        let hash = row
            .get("hash")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        out.push(HlUserFill {
            coin,
            px,
            sz,
            side,
            time_ms,
            oid,
            tid,
            fee,
            fee_token,
            crossed,
            closed_pnl,
            cloid,
            hash,
        });
    }
    Ok(out)
}

/// Parses `POST /info {"type": "orderStatus"}` JSON into typed status & conservation quantities.
///
/// `requested` is the identifier the request was made with. Every response except `unknownOid`
/// must echo that same order: an `oid` lookup needs a matching `order.order.oid`, and a `cloid`
/// lookup needs a matching `order.order.cloid` (a missing or different value is a mismatch and
/// returns an error, which the adapter surfaces as `Observed::Unknown`).
pub fn hl_parse_order_status(
    raw: &Value,
    observed_at: UtcInstant,
    requested: &HlOrderLookup,
) -> Result<HlOrderStatusSnapshot, HlError> {
    let status_tag = req_str(raw, "status")?;
    if status_tag == "unknownOid" {
        return Ok(HlOrderStatusSnapshot {
            state: HlOrderStatusState::UnknownOid,
            raw_status: status_tag.to_owned(),
            coin: None,
            side: None,
            oid: None,
            cloid: None,
            limit_px: None,
            remaining_sz: None,
            orig_sz: None,
            order_timestamp_ms: None,
            status_timestamp_ms: None,
            observed_at,
        });
    }
    if status_tag != "order" {
        return Err(HlError::parse("hl_order_status_unexpected_tag"));
    }
    let outer = raw
        .get("order")
        .ok_or_else(|| HlError::parse("hl_order_status_missing_order"))?;
    let raw_status = req_str(outer, "status")?;
    let state = parse_order_state(raw_status);
    let status_timestamp_ms = outer.get("statusTimestamp").and_then(Value::as_u64);
    let inner = outer
        .get("order")
        .ok_or_else(|| HlError::parse("hl_order_status_missing_inner_order"))?;
    let coin = inner.get("coin").and_then(Value::as_str).map(str::to_owned);
    let side = inner
        .get("side")
        .and_then(Value::as_str)
        .map(parse_hl_side)
        .transpose()?;
    let oid = inner.get("oid").and_then(Value::as_u64);
    let cloid = opt_cloid(inner, "cloid")?;
    let matches_request = match requested {
        HlOrderLookup::Oid(want) => oid == Some(*want),
        HlOrderLookup::Cloid(want) => cloid.as_deref() == Some(want.as_str()),
    };
    if !matches_request {
        return Err(HlError::parse("hl_order_status_identity_mismatch"));
    }
    let limit_px = opt_pos_dec(inner, "limitPx")?;
    let remaining_sz = opt_nonneg_dec(inner, "sz")?;
    let orig_sz = opt_pos_dec(inner, "origSz")?;
    let order_timestamp_ms = inner.get("timestamp").and_then(Value::as_u64);
    Ok(HlOrderStatusSnapshot {
        state,
        raw_status: raw_status.to_owned(),
        coin,
        side,
        oid,
        cloid,
        limit_px,
        remaining_sz,
        orig_sz,
        order_timestamp_ms,
        status_timestamp_ms,
        observed_at,
    })
}

/// Parses `POST /info {"type": "activeAssetData"}` into margin-mode evidence. The response must echo
/// the requested wallet and coin and state `isolated` or `cross` explicitly.
pub(crate) fn hl_parse_active_asset_margin_mode(
    raw: &Value,
    env: HlEnv,
    expected_user: &str,
    expected_coin: &str,
    observed_at: UtcInstant,
) -> Result<HlMarginModeEvidence, HlError> {
    if hl_normalize_address(req_str(raw, "user")?)? != expected_user {
        return Err(HlError::parse("hl_active_asset_user_mismatch"));
    }
    if hl_normalize_coin(req_str(raw, "coin")?)? != expected_coin {
        return Err(HlError::parse("hl_active_asset_coin_mismatch"));
    }
    let leverage = raw
        .get("leverage")
        .ok_or_else(|| HlError::parse("hl_active_asset_missing_leverage"))?;
    HlMarginModeEvidence::new(
        env,
        expected_user,
        expected_coin,
        parse_margin_mode(leverage)?,
        req_u32(leverage, "value")?,
        observed_at,
    )
}
