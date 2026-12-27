//! Double-evidence Toss write safety gate: scope/locks, policy, approval, and sealed grant.
use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

use crate::{
    adapters::toss::{
        env::{reject_toss_live_mode, validate_toss_market_locks, TossEnv},
        order::TossOrderError,
        order_fingerprint::{map_connector_error, map_gate_error, TossNotionalSummary},
    },
    core::{
        is_clean_text, parse_strict_decimal, ConfirmedIntent, Market, Mode, Product, Scope, Venue,
        WritePermit,
    },
    order::{ApprovalRecord, IntentKey, OrderSide, PayloadFingerprint, PolicySnapshot},
};

/// Mandatory double-evidence write guard passed to every [`crate::TossOrderClient`] write method.
#[derive(Debug, Clone, Copy)]
pub struct TossWriteGuard<'a> {
    pub policy: &'a PolicySnapshot,
    pub approval: &'a ApprovalRecord,
    pub intent_key: &'a IntentKey,
    pub scope: &'a Scope,
}

/// Move-only internal grant sealing [`WritePermit`] and [`ConfirmedIntent`] for Toss dispatch.
pub(crate) struct TossDispatchGrant {
    pub(crate) permit: WritePermit,
    pub(crate) intent: ConfirmedIntent,
}

impl TossDispatchGrant {
    pub(crate) fn seal(permit: WritePermit, intent: ConfirmedIntent) -> Self {
        Self { permit, intent }
    }
}

/// Validates Layer-5 scope, `TossEnv::Mock`, non-live mode, US pilot & fractional locks, and dry-run.
pub(crate) fn validate_toss_write_scope(
    scope: &Scope,
    env: TossEnv,
    allow_us_pilot: bool,
    allow_us_fractional: bool,
    dry_run: bool,
    is_fractional: bool,
) -> Result<(), TossOrderError> {
    // Layer 5 (write side): reject TossEnv::Prod and Mode::Live before any ledger or wire call.
    reject_toss_live_mode(scope.mode, env)
        .map_err(|_| TossOrderError::policy_rejected("toss_live_mode_forbidden"))?;
    if scope.venue != Venue::Toss {
        return Err(TossOrderError::pre_send_rejected("venue_mismatch"));
    }
    validate_toss_market_locks(scope.market, allow_us_pilot).map_err(map_connector_error)?;
    if scope.product != Product::Spot {
        return Err(TossOrderError::pre_send_rejected(
            "unsupported_toss_product",
        ));
    }
    if is_fractional {
        if scope.market != Market::Us {
            return Err(TossOrderError::pre_send_rejected("toss_fractional_us_only"));
        }
        if !allow_us_fractional {
            return Err(TossOrderError::pre_send_rejected(
                "toss_us_fractional_disabled",
            ));
        }
    }
    if dry_run {
        return Err(TossOrderError::policy_rejected("toss_dry_run_active"));
    }
    Ok(())
}

pub(crate) fn validate_toss_guard_identity(
    guard: &TossWriteGuard<'_>,
    symbol: &str,
    expected_side: Option<OrderSide>,
) -> Result<(), TossOrderError> {
    guard.intent_key.validate().map_err(map_gate_error)?;
    if guard.scope.account_ref != guard.intent_key.account_id {
        return Err(TossOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    if !is_clean_text(&guard.scope.request_id) {
        return Err(TossOrderError::pre_send_rejected("invalid_request_id"));
    }
    if guard.intent_key.instrument_id != symbol {
        return Err(TossOrderError::pre_send_rejected(
            "toss_intent_symbol_mismatch",
        ));
    }
    if let Some(side) = expected_side {
        if guard.intent_key.side != side {
            return Err(TossOrderError::pre_send_rejected(
                "toss_intent_side_mismatch",
            ));
        }
    }
    Ok(())
}

pub(crate) fn authorize_toss_write(
    guard: &TossWriteGuard<'_>,
    notional: &TossNotionalSummary,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<TossDispatchGrant, TossOrderError> {
    let permit = verify_toss_policy(guard, notional, now)?;
    let confirmed = verify_toss_approval(guard, fingerprint, now)?;
    verify_toss_token_binding(&permit, &confirmed, guard.scope)?;
    Ok(TossDispatchGrant::seal(permit, confirmed))
}

pub(crate) fn verify_toss_token_binding(
    permit: &WritePermit,
    confirmed: &ConfirmedIntent,
    scope: &Scope,
) -> Result<(), TossOrderError> {
    if permit.venue != Venue::Toss {
        return Err(TossOrderError::policy_rejected("policy_venue_mismatch"));
    }
    if permit.mode == Mode::Live {
        return Err(TossOrderError::policy_rejected("toss_live_mode_forbidden"));
    }
    if permit.mode != scope.mode {
        return Err(TossOrderError::policy_rejected("policy_mode_mismatch"));
    }
    if permit.market != scope.market {
        return Err(TossOrderError::policy_rejected("policy_market_mismatch"));
    }
    if permit.product != scope.product {
        return Err(TossOrderError::policy_rejected("policy_product_mismatch"));
    }
    if permit.account_id != confirmed.intent_key.account_id {
        return Err(TossOrderError::approval_rejected(
            "token_account_binding_mismatch",
        ));
    }
    if permit.generation != confirmed.generation {
        return Err(TossOrderError::approval_rejected(
            "token_generation_binding_mismatch",
        ));
    }
    Ok(())
}

fn verify_toss_policy(
    guard: &TossWriteGuard<'_>,
    notional: &TossNotionalSummary,
    now: UtcInstant,
) -> Result<WritePermit, TossOrderError> {
    let policy = guard.policy;
    if guard.scope.mode == Mode::Live || policy.mode == Mode::Live {
        return Err(TossOrderError::policy_rejected("toss_live_mode_forbidden"));
    }
    if policy.revoked {
        return Err(TossOrderError::policy_rejected("policy_revoked"));
    }
    if !policy.allow_orders {
        return Err(TossOrderError::policy_rejected("policy_orders_disallowed"));
    }
    if policy.dry_run {
        return Err(TossOrderError::policy_rejected("policy_dry_run_active"));
    }
    if policy.generation == 0 {
        return Err(TossOrderError::policy_rejected("policy_invalid_generation"));
    }
    if now.utc() >= policy.expires_at.utc() {
        return Err(TossOrderError::policy_rejected("policy_expired"));
    }
    verify_policy_scope_and_limit(policy, guard, notional)?;
    Ok(WritePermit::new_sealed(
        policy.account_id.clone(),
        policy.venue,
        policy.market,
        policy.product,
        policy.mode,
        policy.generation,
    ))
}

fn verify_policy_scope_and_limit(
    policy: &PolicySnapshot,
    guard: &TossWriteGuard<'_>,
    notional: &TossNotionalSummary,
) -> Result<(), TossOrderError> {
    if policy.account_id != guard.intent_key.account_id {
        return Err(TossOrderError::policy_rejected("policy_account_mismatch"));
    }
    if policy.venue != Venue::Toss || policy.venue != guard.scope.venue {
        return Err(TossOrderError::policy_rejected("policy_venue_mismatch"));
    }
    if policy.market != guard.scope.market {
        return Err(TossOrderError::policy_rejected("policy_market_mismatch"));
    }
    if policy.product != guard.scope.product {
        return Err(TossOrderError::policy_rejected("policy_product_mismatch"));
    }
    if policy.mode != guard.scope.mode {
        return Err(TossOrderError::policy_rejected("policy_mode_mismatch"));
    }
    if notional.check_currency && policy.max_notional.currency() != &notional.currency {
        return Err(TossOrderError::policy_rejected(
            "policy_notional_currency_mismatch",
        ));
    }
    let max_text = policy.max_notional.amount();
    let Some(max_notional) = parse_strict_decimal(&max_text) else {
        return Err(TossOrderError::policy_rejected(
            "policy_invalid_max_notional",
        ));
    };
    if max_notional <= Decimal::ZERO {
        return Err(TossOrderError::policy_rejected(
            "policy_non_positive_max_notional",
        ));
    }
    if notional.notional > max_notional {
        return Err(TossOrderError::policy_rejected(
            "policy_notional_limit_exceeded",
        ));
    }
    Ok(())
}

fn verify_toss_approval(
    guard: &TossWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<ConfirmedIntent, TossOrderError> {
    let approval = guard.approval;
    if !is_clean_text(&approval.approval_ref) {
        return Err(TossOrderError::approval_rejected(
            "approval_missing_reference",
        ));
    }
    if &approval.intent_key != guard.intent_key {
        return Err(TossOrderError::approval_rejected(
            "approval_intent_key_mismatch",
        ));
    }
    if &approval.fingerprint != fingerprint {
        return Err(TossOrderError::approval_rejected(
            "approval_fingerprint_mismatch",
        ));
    }
    if approval.generation != guard.policy.generation {
        return Err(TossOrderError::approval_rejected(
            "approval_generation_mismatch",
        ));
    }
    if approval.approved_at.utc() > now.utc() {
        return Err(TossOrderError::approval_rejected(
            "approval_timestamp_in_future",
        ));
    }
    Ok(ConfirmedIntent::new_sealed(
        approval.intent_key.clone(),
        approval.fingerprint.clone(),
        approval.generation,
        approval.approval_ref.clone(),
    ))
}
