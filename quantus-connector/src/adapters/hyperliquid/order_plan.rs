//! Deterministic pure-Decimal portfolio rebalance planner for Hyperliquid perpetuals.
//!
//! Output is plain plan data ([`HlPlannedOrder`]); nothing here signs, sends, or persists.
//!
//! Hard limits enforced before any leg is built: gross leverage is capped at 1x, the caller must
//! confirm `Isolated` margin, and every instrument is resolved from a sealed, fresh, origin- and
//! environment-matched [`crate::HlPerpCatalog`] (never from caller-supplied specs).
//!
//! Uses consistent conservative valuation (`max(mid, limit_px)`) for both pre-trade and post-trade
//! gross exposure across long and short legs, orders reductions first without crediting unconfirmed
//! reductions toward exposure-increasing legs, uses checked Decimal arithmetic throughout, and
//! explicitly exempts exact full reduce-only closes from the `$10 USDC` minimum notional floor.
use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

pub use crate::adapters::hyperliquid::order_plan_types::{
    HlCoinPriceRef, HlMarginMode, HlPlanInput, HlPlanReport, HlPlannedOrder, HlSkippedOrder,
    HlTargetWeight,
};
use crate::{
    adapters::hyperliquid::{
        env::{HlEnv, DEFAULT_HL_MARKET_SLIPPAGE_BPS, MAX_HL_MARKET_SLIPPAGE_BPS},
        errors::HlError,
        order_plan_norm::{
            compute_starting_gross, compute_target_gross, normalize_positions, normalize_prices,
            normalize_targets, resolve_target_specs,
        },
        order_wire::{HlGrouping, HlOrderTypeSpec, HlTimeInForce},
        precision::{
            hl_min_notional_usd, hl_round_perp_price, hl_round_size_down, HlInstrumentSpec,
        },
    },
    core::is_clean_text,
    order::OrderSide,
};

struct PlanContext {
    env: HlEnv,
    account_id: String,
    equity_usd: Decimal,
    max_gross_leverage: Decimal,
    slippage_bps: u16,
    min_notional: Decimal,
    open_orders_notional_usd: Decimal,
    observed_at: UtcInstant,
    attach_builder: bool,
}

struct PlanAccum {
    reductions: Vec<CandidateLeg>,
    increases: Vec<CandidateLeg>,
    skipped: Vec<HlSkippedOrder>,
}

struct CandidateLeg {
    coin: String,
    spec: HlInstrumentSpec,
    side: OrderSide,
    size: Decimal,
    limit_px: Decimal,
    reference_px: Decimal,
    reduce_only: bool,
    current_sz: Decimal,
    added_notional: Decimal,
}

/// Plans deterministic Hyperliquid IOC rebalance orders across a multi-symbol universe.
pub fn hl_plan_rebalance_orders(input: &HlPlanInput<'_>) -> Result<HlPlanReport, HlError> {
    let acct = input.account_id.trim();
    if acct.is_empty() || !is_clean_text(acct) {
        return Err(HlError::invalid_order("hl_plan_invalid_account_id"));
    }
    if input.equity_usd <= Decimal::ZERO {
        return Err(HlError::invalid_order("hl_plan_non_positive_equity"));
    }
    if input.max_gross_leverage <= Decimal::ZERO {
        return Err(HlError::leverage_limit("hl_plan_non_positive_max_leverage"));
    }
    if input.max_gross_leverage > Decimal::ONE {
        return Err(HlError::leverage_limit("hl_plan_max_leverage_above_1x"));
    }
    if input.margin_mode != HlMarginMode::Isolated {
        return Err(HlError::leverage_limit("hl_plan_margin_mode_not_isolated"));
    }
    if input.open_orders_notional_usd < Decimal::ZERO {
        return Err(HlError::leverage_limit("hl_plan_negative_open_orders"));
    }
    let slippage_bps = input.slippage_bps.unwrap_or(DEFAULT_HL_MARKET_SLIPPAGE_BPS);
    if slippage_bps > MAX_HL_MARKET_SLIPPAGE_BPS {
        return Err(HlError::invalid_order("hl_plan_slippage_bps_too_high"));
    }
    input
        .catalog
        .verify_fresh_for_origin(input.env, &input.expected_origin, input.now)?;

    let price_map = normalize_prices(&input.prices)?;
    let pos_map = normalize_positions(&input.current_positions)?;
    let norm_targets = normalize_targets(&input.targets)?;
    let spec_map = resolve_target_specs(input.catalog, &norm_targets)?;

    let starting_gross = compute_starting_gross(&pos_map, &price_map)?;
    let target_gross = compute_target_gross(&norm_targets, &pos_map, &price_map, input.equity_usd)?;
    if target_gross > input.max_gross_leverage {
        return Err(HlError::leverage_limit("hl_plan_target_gross_exceeds_max"));
    }

    let ctx = PlanContext {
        env: input.env,
        account_id: acct.to_owned(),
        equity_usd: input.equity_usd,
        max_gross_leverage: input.max_gross_leverage,
        slippage_bps,
        min_notional: hl_min_notional_usd(),
        open_orders_notional_usd: input.open_orders_notional_usd,
        observed_at: input.observed_at,
        attach_builder: input.attach_builder,
    };

    let mut accum = PlanAccum {
        reductions: Vec::new(),
        increases: Vec::new(),
        skipped: Vec::new(),
    };
    for (coin, target_weight) in norm_targets {
        let spec = spec_map
            .get(&coin)
            .ok_or_else(|| HlError::invalid_order(format!("hl_plan_missing_spec:{coin}")))?;
        let quote = price_map
            .get(&coin)
            .copied()
            .ok_or_else(|| HlError::invalid_order(format!("hl_plan_missing_price:{coin}")))?;
        let current_sz = pos_map.get(&coin).copied().unwrap_or(Decimal::ZERO);
        build_candidate_leg(spec, quote, target_weight, current_sz, &ctx, &mut accum)?;
    }

    assemble_safe_wave(&ctx, starting_gross, target_gross, accum)
}

fn assemble_safe_wave(
    ctx: &PlanContext,
    starting_gross: Decimal,
    target_gross: Decimal,
    accum: PlanAccum,
) -> Result<HlPlanReport, HlError> {
    let PlanAccum {
        reductions,
        increases,
        mut skipped,
    } = accum;
    let has_reductions = !reductions.is_empty();
    let max_gross_usd = ctx
        .max_gross_leverage
        .checked_mul(ctx.equity_usd)
        .ok_or_else(|| HlError::leverage_limit("hl_plan_max_gross_overflow"))?;
    let mut running_unconfirmed_gross = starting_gross;
    let mut orders = Vec::with_capacity(reductions.len().saturating_add(increases.len()));

    for leg in reductions {
        orders.push(leg_to_request(&leg, running_unconfirmed_gross, ctx));
    }

    let mut deferred_any = false;
    for leg in increases {
        let projected_gross_usd = running_unconfirmed_gross
            .checked_add(ctx.open_orders_notional_usd)
            .and_then(|v| v.checked_add(leg.added_notional))
            .ok_or_else(|| HlError::leverage_limit("hl_plan_gross_overflow"))?;
        if projected_gross_usd > max_gross_usd {
            if has_reductions {
                deferred_any = true;
                skipped.push(HlSkippedOrder {
                    coin: leg.coin,
                    raw_delta_sz: leg.size,
                    reason: "hl_plan_awaiting_confirmed_reduction".to_owned(),
                });
                continue;
            }
            return Err(HlError::leverage_limit(
                "hl_plan_leg_exceeds_max_gross_leverage",
            ));
        }
        let req = leg_to_request(&leg, starting_gross, ctx);
        running_unconfirmed_gross = running_unconfirmed_gross
            .checked_add(leg.added_notional)
            .ok_or_else(|| HlError::leverage_limit("hl_plan_gross_overflow"))?;
        orders.push(req);
    }

    let peak_gross_usd = running_unconfirmed_gross
        .checked_add(ctx.open_orders_notional_usd)
        .ok_or_else(|| HlError::leverage_limit("hl_plan_peak_gross_overflow"))?;
    let peak_gross = peak_gross_usd
        .checked_div(ctx.equity_usd)
        .ok_or_else(|| HlError::leverage_limit("hl_plan_peak_leverage_overflow"))?;
    Ok(HlPlanReport {
        target_gross_leverage: target_gross,
        projected_peak_gross_leverage: peak_gross,
        requires_confirmed_reductions_before_increases: deferred_any,
        orders,
        skipped,
    })
}

fn leg_to_request(
    leg: &CandidateLeg,
    current_gross_notional_usd: Decimal,
    ctx: &PlanContext,
) -> HlPlannedOrder {
    HlPlannedOrder {
        env: ctx.env,
        account_id: ctx.account_id.clone(),
        spec: leg.spec.clone(),
        side: leg.side,
        size: leg.size,
        limit_px: leg.limit_px,
        reference_px: leg.reference_px,
        observed_at: ctx.observed_at,
        order_type: HlOrderTypeSpec::Limit {
            tif: HlTimeInForce::Ioc,
        },
        reduce_only: leg.reduce_only,
        grouping: HlGrouping::Na,
        attach_builder: ctx.attach_builder,
        equity_usd: ctx.equity_usd,
        pre_gross_notional_usd: current_gross_notional_usd,
        current_coin_position_sz: leg.current_sz,
        open_orders_notional_usd: ctx.open_orders_notional_usd,
    }
}

fn build_candidate_leg(
    spec: &HlInstrumentSpec,
    quote: HlCoinPriceRef,
    target_weight: Decimal,
    current_sz: Decimal,
    ctx: &PlanContext,
    accum: &mut PlanAccum,
) -> Result<(), HlError> {
    let mid = quote.checked_mid()?;
    let target_notional = ctx
        .equity_usd
        .checked_mul(target_weight)
        .ok_or_else(|| HlError::precision("hl_plan_target_notional_overflow"))?;
    let target_sz = target_notional
        .checked_div(mid)
        .ok_or_else(|| HlError::precision("hl_plan_target_size_overflow"))?;
    let raw_delta = target_sz
        .checked_sub(current_sz)
        .ok_or_else(|| HlError::precision("hl_plan_delta_overflow"))?;
    if raw_delta.is_zero() {
        return Ok(());
    }
    let side = if raw_delta > Decimal::ZERO {
        OrderSide::Buy
    } else {
        OrderSide::Sell
    };
    let is_close_to_flat = target_weight.is_zero() && !current_sz.is_zero();
    let is_same_sign_reduction = !current_sz.is_zero()
        && ((current_sz > Decimal::ZERO && target_sz >= Decimal::ZERO && target_sz < current_sz)
            || (current_sz < Decimal::ZERO
                && target_sz <= Decimal::ZERO
                && target_sz > current_sz));
    let reduce_only = is_close_to_flat || is_same_sign_reduction;
    let raw_sz = if is_close_to_flat {
        current_sz.abs()
    } else {
        raw_delta.abs()
    };
    let Ok(size) = hl_round_size_down(raw_sz, spec.sz_decimals) else {
        accum.skipped.push(HlSkippedOrder {
            coin: spec.coin.clone(),
            raw_delta_sz: raw_delta,
            reason: "hl_size_rounded_to_zero".to_owned(),
        });
        return Ok(());
    };
    let limit_px = compute_protected_limit(quote, side, spec.sz_decimals, ctx.slippage_bps)?;
    let limit_notional = size
        .checked_mul(limit_px)
        .ok_or_else(|| HlError::precision("hl_plan_limit_notional_overflow"))?;
    let ref_notional = size
        .checked_mul(mid)
        .ok_or_else(|| HlError::precision("hl_plan_ref_notional_overflow"))?;
    let is_full_close = reduce_only && size == current_sz.abs();
    if !is_full_close && (limit_notional < ctx.min_notional || ref_notional < ctx.min_notional) {
        accum.skipped.push(HlSkippedOrder {
            coin: spec.coin.clone(),
            raw_delta_sz: raw_delta,
            reason: "hl_notional_below_10_usd".to_owned(),
        });
        return Ok(());
    }
    let added_notional = compute_leg_added_notional(current_sz, side, size, limit_px, mid)?;
    let leg = CandidateLeg {
        coin: spec.coin.clone(),
        spec: spec.clone(),
        side,
        size,
        limit_px,
        reference_px: mid,
        reduce_only,
        current_sz,
        added_notional,
    };
    if reduce_only {
        accum.reductions.push(leg);
    } else {
        accum.increases.push(leg);
    }
    Ok(())
}

/// Computes a slippage-bounded IOC limit price rounded **inward** (buy floored, sell ceiled).
fn compute_protected_limit(
    quote: HlCoinPriceRef,
    side: OrderSide,
    sz_decimals: u32,
    slippage_bps: u16,
) -> Result<Decimal, HlError> {
    let bps = Decimal::from(slippage_bps)
        .checked_div(Decimal::from(10_000_u32))
        .ok_or_else(|| HlError::precision("hl_plan_slippage_div_overflow"))?;
    match side {
        OrderSide::Buy => {
            let mult = Decimal::ONE
                .checked_add(bps)
                .ok_or_else(|| HlError::precision("hl_plan_slippage_overflow"))?;
            let raw = quote
                .ask
                .checked_mul(mult)
                .ok_or_else(|| HlError::precision("hl_plan_buy_limit_overflow"))?;
            hl_round_perp_price(raw, sz_decimals, false)
        }
        OrderSide::Sell => {
            let mult = Decimal::ONE
                .checked_sub(bps)
                .ok_or_else(|| HlError::precision("hl_plan_slippage_overflow"))?;
            let raw = quote
                .bid
                .checked_mul(mult)
                .ok_or_else(|| HlError::precision("hl_plan_sell_limit_overflow"))?;
            hl_round_perp_price(raw, sz_decimals, true)
        }
    }
}

fn compute_leg_added_notional(
    current_sz: Decimal,
    side: OrderSide,
    size: Decimal,
    limit_px: Decimal,
    mid: Decimal,
) -> Result<Decimal, HlError> {
    let delta = if side == OrderSide::Buy { size } else { -size };
    let post_sz = current_sz
        .checked_add(delta)
        .ok_or_else(|| HlError::precision("hl_plan_post_size_overflow"))?;
    let worst_px = limit_px.max(mid);
    let post_gross = post_sz
        .abs()
        .checked_mul(worst_px)
        .ok_or_else(|| HlError::precision("hl_plan_post_gross_overflow"))?;
    let pre_gross = current_sz
        .abs()
        .checked_mul(mid)
        .ok_or_else(|| HlError::precision("hl_plan_pre_gross_overflow"))?;
    Ok(post_gross
        .checked_sub(pre_gross)
        .ok_or_else(|| HlError::precision("hl_plan_added_notional_overflow"))?
        .max(Decimal::ZERO))
}
