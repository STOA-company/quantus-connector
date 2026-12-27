//! Pre-send GRVT order grid validation, notional/slippage planning, TP/SL checks, and client IDs.
use qb_types::Qty;
use rust_decimal::Decimal;

use crate::{
    adapters::grvt::{
        env::{
            format_grvt_decimal, grvt_is_valid_sub_account_id, is_valid_hex_prefixed,
            normalize_grvt_perp_instrument, validate_slippage_bps,
            DEFAULT_GRVT_MARKET_SLIPPAGE_BPS,
        },
        order::{
            GrvtAttachedTpSl, GrvtNewOrderRequest, GrvtOrderError, GrvtOrderKind, GrvtTimeInForce,
        },
        order_fingerprint::grvt_protected_market_bound,
        read::{GrvtInstrumentSpec, GrvtMarginMode},
        signing::{
            grvt_client_order_id, grvt_price_int, grvt_require_zero_builder_fee, grvt_scaled_int,
        },
    },
    core::is_clean_text,
    order::{IntentKey, OrderSide},
};

pub(crate) const GRVT_GTT_EXPIRY_SECS: i64 = 29 * 24 * 3600;
pub(crate) const GRVT_IOC_EXPIRY_SECS: i64 = 3600;

pub(crate) struct ValidatedGrvtOrderPlan {
    pub(crate) native_instrument: String,
    pub(crate) effective_price: Decimal,
    pub(crate) tif_wire: &'static str,
    pub(crate) expiry_secs: i64,
    pub(crate) slippage_bps: Option<u16>,
    pub(crate) ref_notional: Decimal,
    pub(crate) bound_notional: Decimal,
    pub(crate) requested_qty: Qty,
    pub(crate) tp_price: Option<Decimal>,
    pub(crate) sl_price: Option<Decimal>,
}

pub(crate) struct ResolvedGrvtClientIds {
    pub(crate) parent: String,
    pub(crate) tp: String,
    pub(crate) sl: String,
}

struct PricedOrderPlan {
    effective_price: Decimal,
    tif_wire: &'static str,
    expiry_secs: i64,
    slippage_bps: Option<u16>,
    ref_notional: Decimal,
    bound_notional: Decimal,
}

pub(crate) fn validate_and_plan_order(
    request: &GrvtNewOrderRequest,
) -> Result<ValidatedGrvtOrderPlan, GrvtOrderError> {
    if request.margin_mode != GrvtMarginMode::Isolated {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_isolated_margin_only",
        ));
    }
    if request.reduce_only
        && request
            .attached_tp_sl
            .as_ref()
            .is_some_and(GrvtAttachedTpSl::is_active)
    {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_reduce_only_forbids_tpsl",
        ));
    }
    if !grvt_is_valid_sub_account_id(&request.sub_account_id) {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_invalid_sub_account_id",
        ));
    }
    if let Some(fee) = request.builder_fee_override.as_deref() {
        grvt_require_zero_builder_fee(fee)
            .map_err(|_| GrvtOrderError::pre_send_rejected("grvt_builder_fee_non_zero"))?;
    }
    let inst = normalize_grvt_perp_instrument(&request.instrument)
        .map_err(GrvtOrderError::pre_send_rejected)?;
    validate_instrument_spec(&inst.native, &request.instrument_spec)?;
    validate_size_on_grid(request.size, &request.instrument_spec)?;
    let requested_qty = Qty::parse(&format_grvt_decimal(request.size))
        .map_err(|_| GrvtOrderError::pre_send_rejected("grvt_invalid_size"))?;
    let priced = plan_price_and_notionals(request)?;
    let (tp_price, sl_price) = validate_attached_tpsl(
        request.side,
        priced.effective_price,
        request.instrument_spec.tick_size,
        request.attached_tp_sl.as_ref(),
    )?;
    Ok(ValidatedGrvtOrderPlan {
        native_instrument: inst.native,
        effective_price: priced.effective_price,
        tif_wire: priced.tif_wire,
        expiry_secs: priced.expiry_secs,
        slippage_bps: priced.slippage_bps,
        ref_notional: priced.ref_notional,
        bound_notional: priced.bound_notional,
        requested_qty,
        tp_price,
        sl_price,
    })
}

pub(crate) fn resolve_order_client_ids(
    intent_key: &IntentKey,
    request: &GrvtNewOrderRequest,
) -> Result<ResolvedGrvtClientIds, GrvtOrderError> {
    let base_key = match &request.client_key_override {
        Some(custom) => {
            if !is_clean_text(custom) {
                return Err(GrvtOrderError::pre_send_rejected(
                    "grvt_invalid_client_key_override",
                ));
            }
            custom.clone()
        }
        None => intent_key.client_order_id(),
    };
    Ok(ResolvedGrvtClientIds {
        parent: grvt_client_order_id(&base_key),
        tp: grvt_client_order_id(&format!("{base_key}:tp")),
        sl: grvt_client_order_id(&format!("{base_key}:sl")),
    })
}

fn validate_instrument_spec(
    expected_native: &str,
    spec: &GrvtInstrumentSpec,
) -> Result<(), GrvtOrderError> {
    let spec_inst = normalize_grvt_perp_instrument(&spec.instrument)
        .map_err(GrvtOrderError::pre_send_rejected)?;
    if spec_inst.native != expected_native {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_instrument_spec_mismatch",
        ));
    }
    if !is_valid_hex_prefixed(&spec.instrument_hash, 64) {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_invalid_instrument_hash",
        ));
    }
    if spec.base_decimals > 18 {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_invalid_base_decimals",
        ));
    }
    if spec.tick_size <= Decimal::ZERO || spec.min_size <= Decimal::ZERO {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_invalid_instrument_grid",
        ));
    }
    Ok(())
}

fn validate_size_on_grid(size: Decimal, spec: &GrvtInstrumentSpec) -> Result<(), GrvtOrderError> {
    if size <= Decimal::ZERO {
        return Err(GrvtOrderError::pre_send_rejected("grvt_non_positive_size"));
    }
    if size < spec.min_size {
        return Err(GrvtOrderError::pre_send_rejected("grvt_size_below_min"));
    }
    let rem = size
        .checked_rem(spec.min_size)
        .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_size_step_check_failed"))?;
    if !rem.is_zero() {
        return Err(GrvtOrderError::pre_send_rejected("grvt_size_off_step"));
    }
    grvt_scaled_int(size, spec.base_decimals)
        .map_err(|_| GrvtOrderError::pre_send_rejected("grvt_size_scale_overflow"))?;
    Ok(())
}

fn plan_price_and_notionals(
    request: &GrvtNewOrderRequest,
) -> Result<PricedOrderPlan, GrvtOrderError> {
    let tick = request.instrument_spec.tick_size;
    match request.kind {
        GrvtOrderKind::Limit {
            limit_price,
            time_in_force,
        } => {
            if request.market_reference_price.is_some() {
                return Err(GrvtOrderError::pre_send_rejected(
                    "grvt_limit_order_forbids_reference_price",
                ));
            }
            if limit_price <= Decimal::ZERO {
                return Err(GrvtOrderError::pre_send_rejected("grvt_non_positive_price"));
            }
            let rem = limit_price
                .checked_rem(tick)
                .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_price_tick_check_failed"))?;
            if !rem.is_zero() {
                return Err(GrvtOrderError::pre_send_rejected("grvt_price_off_tick"));
            }
            grvt_price_int(limit_price)
                .map_err(|_| GrvtOrderError::pre_send_rejected("grvt_price_scale_overflow"))?;
            let notional = request
                .size
                .checked_mul(limit_price)
                .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_notional_overflow"))?;
            let expiry_secs = match time_in_force {
                GrvtTimeInForce::GoodTillTime => GRVT_GTT_EXPIRY_SECS,
                GrvtTimeInForce::ImmediateOrCancel => GRVT_IOC_EXPIRY_SECS,
            };
            Ok(PricedOrderPlan {
                effective_price: limit_price,
                tif_wire: time_in_force.as_wire_str(),
                expiry_secs,
                slippage_bps: None,
                ref_notional: notional,
                bound_notional: notional,
            })
        }
        GrvtOrderKind::ProtectedMarketIoc { slippage_bps } => {
            let bps =
                validate_slippage_bps(slippage_bps.unwrap_or(DEFAULT_GRVT_MARKET_SLIPPAGE_BPS))
                    .map_err(GrvtOrderError::pre_send_rejected)?;
            let ref_px = request.market_reference_price.ok_or_else(|| {
                GrvtOrderError::policy_rejected("grvt_market_reference_price_required")
            })?;
            if ref_px <= Decimal::ZERO {
                return Err(GrvtOrderError::policy_rejected(
                    "grvt_non_positive_market_reference_price",
                ));
            }
            let bound = grvt_protected_market_bound(request.side, ref_px, bps, tick)?;
            grvt_price_int(bound)
                .map_err(|_| GrvtOrderError::pre_send_rejected("grvt_price_scale_overflow"))?;
            let ref_notional = request
                .size
                .checked_mul(ref_px)
                .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_notional_overflow"))?;
            let bound_notional = request
                .size
                .checked_mul(bound)
                .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_notional_overflow"))?;
            Ok(PricedOrderPlan {
                effective_price: bound,
                tif_wire: "IMMEDIATE_OR_CANCEL",
                expiry_secs: GRVT_IOC_EXPIRY_SECS,
                slippage_bps: Some(bps),
                ref_notional,
                bound_notional,
            })
        }
    }
}

fn validate_attached_tpsl(
    side: OrderSide,
    entry_price: Decimal,
    tick: Decimal,
    tpsl: Option<&GrvtAttachedTpSl>,
) -> Result<(Option<Decimal>, Option<Decimal>), GrvtOrderError> {
    let Some(spec) = tpsl else {
        return Ok((None, None));
    };
    let is_long = side == OrderSide::Buy;
    if let Some(tp) = spec.tp_price {
        validate_trigger_price(tp, tick, "take_profit")?;
        if (tp > entry_price) != is_long {
            return Err(GrvtOrderError::pre_send_rejected(
                "grvt_take_profit_wrong_side",
            ));
        }
    }
    if let Some(sl) = spec.sl_price {
        validate_trigger_price(sl, tick, "stop_loss")?;
        if (sl < entry_price) != is_long {
            return Err(GrvtOrderError::pre_send_rejected(
                "grvt_stop_loss_wrong_side",
            ));
        }
    }
    Ok((spec.tp_price, spec.sl_price))
}

fn validate_trigger_price(
    price: Decimal,
    tick: Decimal,
    label: &str,
) -> Result<(), GrvtOrderError> {
    if price <= Decimal::ZERO {
        return Err(GrvtOrderError::pre_send_rejected(format!(
            "grvt_{label}_non_positive"
        )));
    }
    let rem = price
        .checked_rem(tick)
        .ok_or_else(|| GrvtOrderError::pre_send_rejected(format!("grvt_{label}_tick_error")))?;
    if !rem.is_zero() {
        return Err(GrvtOrderError::pre_send_rejected(format!(
            "grvt_{label}_off_tick"
        )));
    }
    Ok(())
}
