//! Checked-Decimal exposure/reduce-only validation and policy/approval verification helpers.
use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

use crate::{
    adapters::hyperliquid::{
        errors::HlError,
        exposure_book::{PendingLeg, PendingView, SnapshotId},
        order::HlNewOrderRequest,
        order_evidence::exchange_watermark_ms,
        order_gate::HlWriteGuard,
    },
    core::{is_clean_text, parse_strict_decimal, Market, Mode, Product, Scope, Venue},
    order::{IntentKey, OrderSide, PayloadFingerprint},
};

/// Checks the reduce-only contract and the worst gross exposure reachable by any fill order of this
/// order and all pending ones. Returns the leg to reserve and the notional the order itself adds.
pub(crate) fn verify_reduce_only_and_exposure(
    request: &HlNewOrderRequest,
    pending: &PendingView<'_>,
    max_gross_leverage: Decimal,
) -> Result<(PendingLeg, Decimal), HlError> {
    if max_gross_leverage <= Decimal::ZERO {
        return Err(HlError::leverage_limit(
            "hl_non_positive_max_gross_leverage",
        ));
    }
    let cur_sz = request.exposure.current_coin_position_sz;
    if request.reduce_only {
        let reduces = match request.side {
            OrderSide::Buy => cur_sz < Decimal::ZERO,
            OrderSide::Sell => cur_sz > Decimal::ZERO,
        };
        if !reduces || request.size > cur_sz.abs() {
            return Err(HlError::invalid_order(
                "hl_reduce_only_not_reducing_position",
            ));
        }
    }
    let leg = PendingLeg::from_request(request)?;
    let projection = pending.project(&leg, &request.exposure)?;
    let projected = projection
        .gross_usd
        .checked_div(request.exposure.equity_usd)
        .ok_or_else(|| HlError::leverage_limit("hl_gross_leverage_division_overflow"))?;
    // A reduce-only order is an exit and stays allowed above the cap. The one exception: it frees a
    // pending reversal to open a larger opposite position; cancel that reversal first.
    let blocks = !request.reduce_only || projection.added_usd > Decimal::ZERO;
    if blocks && projected > max_gross_leverage {
        return Err(HlError::leverage_limit(format!(
            "hl_gross_leverage_{}_exceeds_max_{}",
            projected.normalize(),
            max_gross_leverage.normalize()
        )));
    }
    Ok((leg, projection.added_usd))
}

/// Requires that new exposure comes from the declared single writer of the wallet and uses a
/// snapshot taken under its ownership.
pub(crate) fn verify_exposure_ownership(
    request: &HlNewOrderRequest,
    owner_since: Option<UtcInstant>,
    mode: Mode,
) -> Result<(), HlError> {
    if request.reduce_only {
        return Ok(());
    }
    let Some(since) = owner_since else {
        return match mode {
            Mode::Live => Err(HlError::live_mode_forbidden(
                "hl_live_requires_exposure_owner_since",
            )),
            Mode::Paper | Mode::Demo => Ok(()),
        };
    };
    if SnapshotId::of(&request.exposure).is_after(since, exchange_watermark_ms(since)?) {
        Ok(())
    } else {
        Err(HlError::leverage_limit(
            "hl_exposure_predates_writer_ownership",
        ))
    }
}

pub(crate) fn validate_write_scope(
    scope: &Scope,
    intent_key: &IntentKey,
    side: OrderSide,
) -> Result<(), HlError> {
    if scope.venue != Venue::Hyperliquid {
        return Err(HlError::invalid_order("hl_scope_venue_mismatch"));
    }
    if scope.market != Market::Crypto || scope.product != Product::Linear {
        return Err(HlError::invalid_order("hl_scope_requires_crypto_linear"));
    }
    if !is_clean_text(&scope.request_id) {
        return Err(HlError::invalid_order("hl_invalid_request_id"));
    }
    if scope.account_ref != intent_key.account_id {
        return Err(HlError::invalid_order("hl_scope_account_mismatch"));
    }
    if intent_key.side != side {
        return Err(HlError::invalid_order("hl_intent_side_mismatch"));
    }
    Ok(())
}

pub(crate) fn verify_policy_and_approval(
    guard: &HlWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    ref_notional_usd: Decimal,
    limit_notional_usd: Decimal,
    now: UtcInstant,
) -> Result<(), HlError> {
    let (policy, approval) = (guard.policy, guard.approval);
    if policy.revoked {
        return Err(HlError::live_mode_forbidden("hl_policy_revoked"));
    }
    if !policy.allow_orders {
        return Err(HlError::live_mode_forbidden("hl_policy_orders_disallowed"));
    }
    if policy.dry_run {
        return Err(HlError::live_mode_forbidden("hl_policy_dry_run_active"));
    }
    if policy.generation == 0 || now.utc() >= policy.expires_at.utc() {
        return Err(HlError::live_mode_forbidden("hl_policy_expired_or_invalid"));
    }
    if approval.approved_at.utc() > now.utc() {
        return Err(HlError::live_mode_forbidden(
            "hl_approval_timestamp_in_future",
        ));
    }
    if policy.venue != Venue::Hyperliquid
        || policy.account_id != guard.intent_key.account_id
        || policy.market != guard.scope.market
        || policy.product != guard.scope.product
        || policy.mode != guard.scope.mode
    {
        return Err(HlError::invalid_order("hl_policy_scope_mismatch"));
    }
    if policy.max_notional.currency().as_str() != "USDC" {
        return Err(HlError::invalid_order(
            "hl_policy_notional_currency_mismatch",
        ));
    }
    let max_notional = parse_strict_decimal(&policy.max_notional.amount())
        .ok_or_else(|| HlError::invalid_order("hl_policy_invalid_max_notional"))?;
    if max_notional <= Decimal::ZERO {
        return Err(HlError::invalid_order(
            "hl_policy_non_positive_max_notional",
        ));
    }
    if ref_notional_usd > max_notional {
        return Err(HlError::invalid_order(
            "hl_policy_reference_notional_limit_exceeded",
        ));
    }
    if limit_notional_usd > max_notional {
        return Err(HlError::invalid_order(
            "hl_policy_limit_notional_limit_exceeded",
        ));
    }
    if approval.intent_key != *guard.intent_key
        || approval.fingerprint != *fingerprint
        || approval.generation != policy.generation
        || !is_clean_text(&approval.approval_ref)
    {
        return Err(HlError::invalid_order("hl_approval_mismatch"));
    }
    Ok(())
}
