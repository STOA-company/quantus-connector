//! Deterministic GRVT order/cancel SHA-256 fingerprinting and protected market IOC bound math.
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};

use crate::{
    adapters::grvt::{
        env::{
            format_grvt_decimal, grvt_is_valid_sub_account_id, normalize_grvt_perp_instrument,
            validate_slippage_bps, DEFAULT_GRVT_MARKET_SLIPPAGE_BPS,
        },
        order::{GrvtCancelOrderRequest, GrvtNewOrderRequest, GrvtOrderError, GrvtOrderKind},
        read_orders_parse::is_empty_grvt_order_id,
    },
    core::{is_clean_text, Scope},
    order::{OrderSide, PayloadFingerprint},
    order_gate::OrderGateError,
};

/// Computes the exact tick-aligned protected market IOC price bound:
/// `quantize(reference * (1 ± slippage_bps / 10_000), tick)` (`ceil` for Buy, `floor` for Sell).
pub fn grvt_protected_market_bound(
    side: OrderSide,
    reference_price: Decimal,
    slippage_bps: u16,
    tick_size: Decimal,
) -> Result<Decimal, GrvtOrderError> {
    let bps = validate_slippage_bps(slippage_bps).map_err(GrvtOrderError::pre_send_rejected)?;
    if reference_price <= Decimal::ZERO {
        return Err(GrvtOrderError::policy_rejected(
            "grvt_non_positive_market_reference_price",
        ));
    }
    if tick_size <= Decimal::ZERO {
        return Err(GrvtOrderError::pre_send_rejected("grvt_invalid_tick_size"));
    }
    let delta = Decimal::from(bps)
        .checked_div(Decimal::from(10_000_u32))
        .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_slippage_calc_failed"))?;
    let factor = match side {
        OrderSide::Buy => Decimal::ONE
            .checked_add(delta)
            .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_slippage_overflow"))?,
        OrderSide::Sell => Decimal::ONE
            .checked_sub(delta)
            .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_slippage_underflow"))?,
    };
    let raw = reference_price
        .checked_mul(factor)
        .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_market_bound_overflow"))?;
    let quot = raw
        .checked_div(tick_size)
        .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_tick_div_failed"))?
        .trunc();
    let rem = raw
        .checked_rem(tick_size)
        .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_tick_rem_failed"))?;
    let steps = match side {
        OrderSide::Buy if rem > Decimal::ZERO => quot
            .checked_add(Decimal::ONE)
            .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_market_bound_overflow"))?,
        OrderSide::Buy | OrderSide::Sell => quot,
    };
    let bound = steps
        .checked_mul(tick_size)
        .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_market_bound_overflow"))?;
    if bound <= Decimal::ZERO {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_non_positive_market_bound",
        ));
    }
    Ok(bound)
}

/// Computes the deterministic SHA-256 fingerprint of a GRVT new-order request, binding parent,
/// `market_reference_price`, TP/SL legs, instrument rules, and builder flags.
pub fn grvt_order_fingerprint(
    scope: &Scope,
    request: &GrvtNewOrderRequest,
) -> Result<PayloadFingerprint, GrvtOrderError> {
    let inst = normalize_grvt_perp_instrument(&request.instrument)
        .map_err(GrvtOrderError::pre_send_rejected)?;
    if !grvt_is_valid_sub_account_id(&request.sub_account_id) {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_invalid_sub_account_id",
        ));
    }
    if request.size <= Decimal::ZERO {
        return Err(GrvtOrderError::pre_send_rejected("grvt_non_positive_size"));
    }
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "grvt_order_v1", scope);
    hash_field(&mut hasher, &request.sub_account_id);
    hash_field(&mut hasher, &inst.native);
    hash_field(&mut hasher, &request.instrument_spec.instrument_hash);
    hash_field(
        &mut hasher,
        &request.instrument_spec.base_decimals.to_string(),
    );
    hash_field(
        &mut hasher,
        &format_grvt_decimal(request.instrument_spec.tick_size),
    );
    hash_field(
        &mut hasher,
        &format_grvt_decimal(request.instrument_spec.min_size),
    );
    hash_field(&mut hasher, request.margin_mode.as_wire_str());
    hash_field(&mut hasher, request.side.as_wire_str());
    hash_field(&mut hasher, if request.reduce_only { "1" } else { "0" });
    hash_field(&mut hasher, &format_grvt_decimal(request.size));
    match request.kind {
        GrvtOrderKind::Limit {
            limit_price,
            time_in_force,
        } => {
            hash_field(&mut hasher, "limit");
            hash_field(&mut hasher, &format_grvt_decimal(limit_price));
            hash_field(&mut hasher, time_in_force.as_wire_str());
        }
        GrvtOrderKind::ProtectedMarketIoc { slippage_bps } => {
            hash_field(&mut hasher, "protected_market_ioc");
            let bps = slippage_bps.unwrap_or(DEFAULT_GRVT_MARKET_SLIPPAGE_BPS);
            hash_field(&mut hasher, &bps.to_string());
        }
    }
    hash_opt_decimal(&mut hasher, request.market_reference_price);
    match &request.attached_tp_sl {
        Some(tpsl) => {
            hash_field(&mut hasher, "tpsl_some");
            hash_opt_decimal(&mut hasher, tpsl.tp_price);
            hash_opt_decimal(&mut hasher, tpsl.sl_price);
        }
        None => hash_field(&mut hasher, "tpsl_none"),
    }
    hash_field(
        &mut hasher,
        if request.include_builder_tag {
            "1"
        } else {
            "0"
        },
    );
    hash_opt_str(&mut hasher, request.builder_fee_override.as_deref());
    hash_opt_str(&mut hasher, request.client_key_override.as_deref());
    finalize_fingerprint(hasher)
}

/// Computes the deterministic SHA-256 fingerprint of a GRVT cancel-order request.
pub fn grvt_cancel_fingerprint(
    scope: &Scope,
    request: &GrvtCancelOrderRequest,
) -> Result<PayloadFingerprint, GrvtOrderError> {
    let inst = normalize_grvt_perp_instrument(&request.instrument)
        .map_err(GrvtOrderError::pre_send_rejected)?;
    if !grvt_is_valid_sub_account_id(&request.sub_account_id) {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_invalid_sub_account_id",
        ));
    }
    if is_empty_grvt_order_id(Some(&request.order_id)) || !is_clean_text(&request.order_id) {
        return Err(GrvtOrderError::pre_send_rejected("grvt_invalid_order_id"));
    }
    request
        .original_intent_key
        .validate()
        .map_err(map_gate_error)?;
    let mut hasher = Sha256::new();
    hash_scope_prefix(&mut hasher, "grvt_cancel_v1", scope);
    hash_field(&mut hasher, &request.sub_account_id);
    hash_field(&mut hasher, &inst.native);
    hash_field(&mut hasher, &request.order_id);
    hash_field(&mut hasher, &request.original_intent_key.round_id);
    hash_field(&mut hasher, &request.original_intent_key.account_id);
    hash_field(&mut hasher, &request.original_intent_key.strategy_run_id);
    hash_field(&mut hasher, &request.original_intent_key.instrument_id);
    hash_field(&mut hasher, request.original_intent_key.side.as_wire_str());
    hash_field(
        &mut hasher,
        &request.original_intent_key.leg_seq.to_string(),
    );
    finalize_fingerprint(hasher)
}

fn hash_scope_prefix(hasher: &mut Sha256, tag: &str, scope: &Scope) {
    hash_field(hasher, tag);
    hash_field(hasher, scope.venue.as_wire_str());
    hash_field(hasher, scope.market.as_wire_str());
    hash_field(hasher, scope.product.as_wire_str());
    hash_field(hasher, scope.mode.as_wire_str());
    hash_field(hasher, &scope.account_ref);
}

fn hash_opt_decimal(hasher: &mut Sha256, value: Option<Decimal>) {
    match value {
        Some(v) => hash_field(hasher, &format!("some:{}", format_grvt_decimal(v))),
        None => hash_field(hasher, "none"),
    }
}

fn hash_opt_str(hasher: &mut Sha256, value: Option<&str>) {
    match value {
        Some(s) => {
            hash_field(hasher, "some");
            hash_field(hasher, s);
        }
        None => hash_field(hasher, "none"),
    }
}

fn hash_field(hasher: &mut Sha256, value: &str) {
    hasher.update(value.len().to_string().as_bytes());
    hasher.update(b":");
    hasher.update(value.as_bytes());
    hasher.update(b"|");
}

fn finalize_fingerprint(hasher: Sha256) -> Result<PayloadFingerprint, GrvtOrderError> {
    PayloadFingerprint::parse_hex(hex::encode(hasher.finalize())).map_err(map_gate_error)
}

pub(crate) fn map_gate_error(err: OrderGateError) -> GrvtOrderError {
    match err {
        OrderGateError::InvalidRequest { reason } | OrderGateError::InvalidConfig { reason } => {
            GrvtOrderError::pre_send_rejected(reason)
        }
        OrderGateError::PolicyRejected { reason } => GrvtOrderError::policy_rejected(reason),
        OrderGateError::ApprovalRejected { reason } => GrvtOrderError::approval_rejected(reason),
        OrderGateError::Conflict(conflict) => GrvtOrderError::Conflict(conflict),
        OrderGateError::LedgerUnavailable { reason } => {
            GrvtOrderError::LedgerUnavailable { reason }
        }
        OrderGateError::ClockFailure => GrvtOrderError::ClockFailure,
    }
}
