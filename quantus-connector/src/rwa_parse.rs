//! OKX public SWAP instrument JSON parser and exact-decimal validation helpers for [`crate::rwa::RwaRegistry`].
use qb_types::{time::UtcInstant, Currency, Money};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    core::{is_clean_text, parse_strict_decimal, AssetClass, Product, Venue},
    rwa::{
        RwaInstrumentKey, RwaInstrumentSnapshot, RwaOrderValidationRequest, RwaRejection,
        RwaTradingState, RwaValidatedOrder,
    },
};

pub(crate) fn parse_okx_swap_row(
    row: &Value,
    underlying_name: &str,
    krx_reference_symbol: Option<&str>,
    observed_at: UtcInstant,
    revision: u64,
) -> Result<RwaInstrumentSnapshot, RwaRejection> {
    let obj = row
        .as_object()
        .ok_or_else(|| RwaRejection::new("rwa_okx_row_not_object"))?;
    if obj.get("instType").and_then(Value::as_str) != Some("SWAP") {
        return Err(RwaRejection::new("rwa_okx_row_not_swap"));
    }
    let inst_id = obj
        .get("instId")
        .and_then(Value::as_str)
        .filter(|id| is_clean_text(id))
        .ok_or_else(|| RwaRejection::new("rwa_okx_missing_inst_id"))?;
    let ct_val = parse_positive_field(obj, "ctVal")?;
    let tick_sz = parse_positive_field(obj, "tickSz")?;
    let lot_sz = parse_positive_field(obj, "lotSz")?;
    let min_sz = parse_positive_field(obj, "minSz")?;
    let ct_val_ccy = obj
        .get("ctValCcy")
        .and_then(Value::as_str)
        .and_then(|c| Currency::new(c).ok())
        .ok_or_else(|| RwaRejection::new("rwa_okx_invalid_ct_val_ccy"))?;
    let settle_ccy = obj
        .get("settleCcy")
        .and_then(Value::as_str)
        .and_then(|c| Currency::new(c).ok())
        .ok_or_else(|| RwaRejection::new("rwa_okx_invalid_settle_ccy"))?;
    let state = match obj.get("state").and_then(Value::as_str) {
        Some("live") => RwaTradingState::Live,
        Some("suspend") => RwaTradingState::Suspended,
        Some("preopen" | "test") => return Err(RwaRejection::new("rwa_okx_state_not_tradable")),
        Some(_) => RwaTradingState::Delisted,
        None => return Err(RwaRejection::new("rwa_okx_missing_state")),
    };
    let snapshot = RwaInstrumentSnapshot {
        key: RwaInstrumentKey::new(Venue::Okx, inst_id, Product::Linear),
        underlying_asset_class: AssetClass::Equity,
        underlying_name: underlying_name.to_owned(),
        krx_reference_symbol: krx_reference_symbol.map(str::to_owned),
        ct_val,
        ct_val_ccy,
        settle_ccy,
        tick_sz,
        lot_sz,
        min_sz,
        state,
        observed_at,
        revision,
    };
    validate_snapshot(&snapshot)?;
    Ok(snapshot)
}

pub(crate) fn validate_snapshot(snapshot: &RwaInstrumentSnapshot) -> Result<(), RwaRejection> {
    if !is_clean_text(&snapshot.key.inst_id) || !is_clean_text(&snapshot.underlying_name) {
        return Err(RwaRejection::new("rwa_invalid_snapshot_identifier"));
    }
    if snapshot.revision == 0 {
        return Err(RwaRejection::new("rwa_invalid_snapshot_revision"));
    }
    if snapshot.ct_val <= Decimal::ZERO
        || snapshot.tick_sz <= Decimal::ZERO
        || snapshot.lot_sz <= Decimal::ZERO
        || snapshot.min_sz <= Decimal::ZERO
    {
        return Err(RwaRejection::new("rwa_non_positive_snapshot_unit"));
    }
    if snapshot
        .min_sz
        .checked_rem(snapshot.lot_sz)
        .is_none_or(|rem| !rem.is_zero())
    {
        return Err(RwaRejection::new("rwa_min_sz_not_multiple_of_lot_sz"));
    }
    Ok(())
}

pub(crate) fn validate_snapshot_tradable(
    snapshot: &RwaInstrumentSnapshot,
    now: UtcInstant,
    max_snapshot_age_secs: i64,
) -> Result<(), RwaRejection> {
    match snapshot.state {
        RwaTradingState::Live => {}
        RwaTradingState::Suspended => return Err(RwaRejection::new("rwa_instrument_suspended")),
        RwaTradingState::Delisted => return Err(RwaRejection::new("rwa_instrument_delisted")),
    }
    let now_secs = now.utc().unix_timestamp();
    let obs_secs = snapshot.observed_at.utc().unix_timestamp();
    if now_secs < obs_secs {
        return Err(RwaRejection::new("rwa_snapshot_clock_skew"));
    }
    if now_secs.saturating_sub(obs_secs) > max_snapshot_age_secs {
        return Err(RwaRejection::new("rwa_snapshot_stale"));
    }
    Ok(())
}

pub(crate) fn validate_revision_and_units(
    snapshot: &RwaInstrumentSnapshot,
    request: &RwaOrderValidationRequest,
) -> Result<(), RwaRejection> {
    if snapshot.revision != request.expected_revision {
        return Err(RwaRejection::new("rwa_revision_changed"));
    }
    if snapshot.ct_val != request.expected_ct_val {
        return Err(RwaRejection::new("rwa_ct_val_changed"));
    }
    if snapshot.tick_sz != request.expected_tick_sz {
        return Err(RwaRejection::new("rwa_tick_sz_changed"));
    }
    if snapshot.lot_sz != request.expected_lot_sz {
        return Err(RwaRejection::new("rwa_lot_sz_changed"));
    }
    if snapshot.settle_ccy != request.settle_ccy {
        return Err(RwaRejection::new("rwa_settle_ccy_mismatch"));
    }
    Ok(())
}

pub(crate) fn validate_price_and_size_grid(
    snapshot: &RwaInstrumentSnapshot,
    request: &RwaOrderValidationRequest,
) -> Result<(), RwaRejection> {
    if request.price <= Decimal::ZERO {
        return Err(RwaRejection::new("rwa_non_positive_price"));
    }
    if request.contracts <= Decimal::ZERO {
        return Err(RwaRejection::new("rwa_non_positive_contracts"));
    }
    if request.contracts < snapshot.min_sz {
        return Err(RwaRejection::new("rwa_below_min_sz"));
    }
    if request
        .price
        .checked_rem(snapshot.tick_sz)
        .is_none_or(|rem| !rem.is_zero())
    {
        return Err(RwaRejection::new("rwa_price_tick_grid_mismatch"));
    }
    if request
        .contracts
        .checked_rem(snapshot.lot_sz)
        .is_none_or(|rem| !rem.is_zero())
    {
        return Err(RwaRejection::new("rwa_qty_lot_grid_mismatch"));
    }
    Ok(())
}

pub(crate) fn compute_validated_economics(
    snapshot: &RwaInstrumentSnapshot,
    request: &RwaOrderValidationRequest,
    verified_at: UtcInstant,
) -> Result<RwaValidatedOrder, RwaRejection> {
    let underlying_quantity = request
        .contracts
        .checked_mul(snapshot.ct_val)
        .ok_or_else(|| RwaRejection::new("rwa_quantity_overflow"))?;
    let one_contract_dec = snapshot
        .ct_val
        .checked_mul(request.price)
        .ok_or_else(|| RwaRejection::new("rwa_notional_overflow"))?;
    let order_notional_dec = underlying_quantity
        .checked_mul(request.price)
        .ok_or_else(|| RwaRejection::new("rwa_notional_overflow"))?;
    let one_contract_notional = Money::parse(
        &one_contract_dec.normalize().to_string(),
        snapshot.settle_ccy.clone(),
    )
    .map_err(|_| RwaRejection::new("rwa_invalid_one_contract_notional"))?;
    let order_notional = Money::parse(
        &order_notional_dec.normalize().to_string(),
        snapshot.settle_ccy.clone(),
    )
    .map_err(|_| RwaRejection::new("rwa_invalid_order_notional"))?;
    Ok(RwaValidatedOrder {
        key: snapshot.key.clone(),
        contracts: request.contracts.normalize(),
        underlying_quantity: underlying_quantity.normalize(),
        one_contract_notional,
        order_notional,
        revision: snapshot.revision,
        verified_at,
    })
}

/// Detects KRX domestic spot equity codes (`005930`, `A005930`, `005930.KS`, `005930.KQ`).
pub(crate) fn is_krx_spot_symbol(symbol: &str) -> bool {
    let trimmed = symbol.trim();
    let core = trimmed
        .strip_prefix('A')
        .or_else(|| trimmed.strip_prefix('a'))
        .or_else(|| trimmed.strip_suffix(".KS"))
        .or_else(|| trimmed.strip_suffix(".KQ"))
        .or_else(|| trimmed.strip_suffix(".ks"))
        .or_else(|| trimmed.strip_suffix(".kq"))
        .unwrap_or(trimmed);
    core.len() == 6 && core.bytes().all(|byte| byte.is_ascii_digit())
}

fn parse_positive_field(obj: &Map<String, Value>, field: &str) -> Result<Decimal, RwaRejection> {
    let raw = obj
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| RwaRejection::new(format!("rwa_okx_missing_{field}")))?;
    let dec = parse_strict_decimal(raw)
        .ok_or_else(|| RwaRejection::new(format!("rwa_okx_invalid_{field}")))?;
    if dec <= Decimal::ZERO {
        return Err(RwaRejection::new(format!("rwa_okx_non_positive_{field}")));
    }
    Ok(dec)
}
