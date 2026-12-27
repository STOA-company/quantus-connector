//! Input normalization, duplicate rejection, and checked-Decimal starting/target gross leverage helpers.
use std::collections::{BTreeMap, BTreeSet};

use rust_decimal::Decimal;

use crate::adapters::hyperliquid::{
    account::HlPerpCatalog,
    env::hl_normalize_coin,
    errors::HlError,
    order_plan::{HlCoinPriceRef, HlTargetWeight},
    precision::HlInstrumentSpec,
};

/// Resolves every target coin through the sealed catalog (`resolve_verified`: known coin, not
/// delisted, forward and reverse asset-index maps agree). Callers cannot supply raw specs.
pub(crate) fn resolve_target_specs(
    catalog: &HlPerpCatalog,
    targets: &[(String, Decimal)],
) -> Result<BTreeMap<String, HlInstrumentSpec>, HlError> {
    let mut map = BTreeMap::new();
    for (coin, _) in targets {
        let spec = catalog.resolve_verified(coin)?;
        spec.validate()?;
        map.insert(coin.clone(), spec.clone());
    }
    Ok(map)
}

pub(crate) fn normalize_prices(
    prices: &BTreeMap<String, HlCoinPriceRef>,
) -> Result<BTreeMap<String, HlCoinPriceRef>, HlError> {
    let mut map = BTreeMap::new();
    for (raw_coin, &quote) in prices {
        let coin = hl_normalize_coin(raw_coin)?;
        if quote.bid <= Decimal::ZERO || quote.ask <= Decimal::ZERO || quote.bid > quote.ask {
            return Err(HlError::invalid_order(format!(
                "hl_plan_invalid_quote:{coin}"
            )));
        }
        let _ = quote.checked_mid()?;
        if map.insert(coin, quote).is_some() {
            return Err(HlError::invalid_order("hl_plan_duplicate_price_coin"));
        }
    }
    Ok(map)
}

pub(crate) fn normalize_positions(
    positions: &BTreeMap<String, Decimal>,
) -> Result<BTreeMap<String, Decimal>, HlError> {
    let mut map = BTreeMap::new();
    for (raw_coin, &sz) in positions {
        let coin = hl_normalize_coin(raw_coin)?;
        if map.insert(coin, sz).is_some() {
            return Err(HlError::invalid_order("hl_plan_duplicate_position_coin"));
        }
    }
    Ok(map)
}

pub(crate) fn normalize_targets(
    targets: &[HlTargetWeight],
) -> Result<Vec<(String, Decimal)>, HlError> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(targets.len());
    for t in targets {
        let coin = hl_normalize_coin(&t.coin)?;
        if !seen.insert(coin.clone()) {
            return Err(HlError::invalid_order("hl_plan_duplicate_target_coin"));
        }
        out.push((coin, t.target_weight));
    }
    Ok(out)
}

pub(crate) fn compute_starting_gross(
    positions: &BTreeMap<String, Decimal>,
    prices: &BTreeMap<String, HlCoinPriceRef>,
) -> Result<Decimal, HlError> {
    let mut gross = Decimal::ZERO;
    for (coin, &sz) in positions {
        if sz.is_zero() {
            continue;
        }
        let quote = prices.get(coin).copied().ok_or_else(|| {
            HlError::invalid_order(format!("hl_plan_missing_price_for_open_position:{coin}"))
        })?;
        let mid = quote.checked_mid()?;
        let ntl = sz
            .abs()
            .checked_mul(mid)
            .ok_or_else(|| HlError::leverage_limit("hl_plan_starting_gross_overflow"))?;
        gross = gross
            .checked_add(ntl)
            .ok_or_else(|| HlError::leverage_limit("hl_plan_starting_gross_overflow"))?;
    }
    Ok(gross)
}

pub(crate) fn compute_target_gross(
    targets: &[(String, Decimal)],
    positions: &BTreeMap<String, Decimal>,
    prices: &BTreeMap<String, HlCoinPriceRef>,
    equity_usd: Decimal,
) -> Result<Decimal, HlError> {
    let mut target_coins = BTreeSet::new();
    let mut gross = Decimal::ZERO;
    for (coin, weight) in targets {
        target_coins.insert(coin.as_str());
        gross = gross
            .checked_add(weight.abs())
            .ok_or_else(|| HlError::leverage_limit("hl_plan_target_gross_overflow"))?;
    }
    for (coin, &sz) in positions {
        if sz.is_zero() || target_coins.contains(coin.as_str()) {
            continue;
        }
        let quote = prices.get(coin).copied().ok_or_else(|| {
            HlError::invalid_order(format!("hl_plan_missing_price_for_open_position:{coin}"))
        })?;
        let mid = quote.checked_mid()?;
        let omitted_ntl = sz
            .abs()
            .checked_mul(mid)
            .ok_or_else(|| HlError::leverage_limit("hl_plan_omitted_notional_overflow"))?;
        let omitted_weight = omitted_ntl
            .checked_div(equity_usd)
            .ok_or_else(|| HlError::leverage_limit("hl_plan_omitted_weight_overflow"))?;
        gross = gross
            .checked_add(omitted_weight)
            .ok_or_else(|| HlError::leverage_limit("hl_plan_target_gross_overflow"))?;
    }
    Ok(gross)
}
