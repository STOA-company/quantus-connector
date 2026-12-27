//! Two-stage Bybit V5 order safety gate: scope/mode checks, policy, approval, and sealed grant.
use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

use crate::{
    adapters::bybit::{
        order::BybitOrderError,
        order_fingerprint::{map_gate_error, BybitNotionalSummary},
    },
    core::{
        is_clean_text, parse_strict_decimal, ConfirmedIntent, Market, Mode, Product, Scope, Venue,
        WritePermit,
    },
    order::{ApprovalRecord, IntentKey, OrderSide, PayloadFingerprint, PolicySnapshot},
};

/// Mandatory double-evidence write guard passed to every [`crate::BybitOrderClient`] write method.
#[derive(Debug, Clone, Copy)]
pub struct BybitWriteGuard<'a> {
    pub policy: &'a PolicySnapshot,
    pub approval: &'a ApprovalRecord,
    pub intent_key: &'a IntentKey,
    pub scope: &'a Scope,
}

/// Move-only internal grant sealing [`WritePermit`] and [`ConfirmedIntent`] for Bybit dispatch.
pub(crate) struct BybitDispatchGrant {
    pub(crate) permit: WritePermit,
    pub(crate) intent: ConfirmedIntent,
}

impl BybitDispatchGrant {
    pub(crate) fn seal(permit: WritePermit, intent: ConfirmedIntent) -> Self {
        Self { permit, intent }
    }
}

pub(crate) fn validate_bybit_write_scope(scope: &Scope) -> Result<(), BybitOrderError> {
    if scope.mode == Mode::Live {
        return Err(BybitOrderError::policy_rejected(
            "bybit_live_mode_forbidden",
        ));
    }
    if scope.venue != Venue::Bybit {
        return Err(BybitOrderError::pre_send_rejected("venue_mismatch"));
    }
    if scope.market != Market::Crypto {
        return Err(BybitOrderError::pre_send_rejected("unsupported_market"));
    }
    match scope.product {
        Product::Spot | Product::Linear => Ok(()),
        Product::Future | Product::Option => Err(BybitOrderError::pre_send_rejected(
            "unsupported_bybit_product",
        )),
    }
}

pub(crate) fn validate_bybit_guard_identity(
    guard: &BybitWriteGuard<'_>,
    canonical_symbol: &str,
    expected_side: Option<OrderSide>,
) -> Result<(), BybitOrderError> {
    guard.intent_key.validate().map_err(map_gate_error)?;
    if guard.scope.account_ref != guard.intent_key.account_id {
        return Err(BybitOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    if !is_clean_text(&guard.scope.request_id) {
        return Err(BybitOrderError::pre_send_rejected("invalid_request_id"));
    }
    if guard.intent_key.instrument_id != canonical_symbol {
        return Err(BybitOrderError::pre_send_rejected(
            "bybit_intent_symbol_mismatch",
        ));
    }
    if let Some(side) = expected_side {
        if guard.intent_key.side != side {
            return Err(BybitOrderError::pre_send_rejected(
                "bybit_intent_side_mismatch",
            ));
        }
    }
    Ok(())
}

pub(crate) fn authorize_bybit_write(
    guard: &BybitWriteGuard<'_>,
    notional: &BybitNotionalSummary,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<BybitDispatchGrant, BybitOrderError> {
    let permit = verify_bybit_policy(guard, notional, now)?;
    let confirmed = verify_bybit_approval(guard, fingerprint, now)?;
    verify_bybit_token_binding(&permit, &confirmed, guard.scope)?;
    Ok(BybitDispatchGrant::seal(permit, confirmed))
}

pub(crate) fn verify_bybit_token_binding(
    permit: &WritePermit,
    confirmed: &ConfirmedIntent,
    scope: &Scope,
) -> Result<(), BybitOrderError> {
    if permit.venue != Venue::Bybit {
        return Err(BybitOrderError::policy_rejected("policy_venue_mismatch"));
    }
    if permit.mode == Mode::Live {
        return Err(BybitOrderError::policy_rejected(
            "bybit_live_mode_forbidden",
        ));
    }
    if permit.mode != scope.mode {
        return Err(BybitOrderError::policy_rejected("policy_mode_mismatch"));
    }
    if permit.product != scope.product {
        return Err(BybitOrderError::policy_rejected("policy_product_mismatch"));
    }
    if permit.account_id != confirmed.intent_key.account_id {
        return Err(BybitOrderError::approval_rejected(
            "token_account_binding_mismatch",
        ));
    }
    if permit.generation != confirmed.generation {
        return Err(BybitOrderError::approval_rejected(
            "token_generation_binding_mismatch",
        ));
    }
    Ok(())
}

fn verify_bybit_policy(
    guard: &BybitWriteGuard<'_>,
    notional: &BybitNotionalSummary,
    now: UtcInstant,
) -> Result<WritePermit, BybitOrderError> {
    let policy = guard.policy;
    if guard.scope.mode == Mode::Live || policy.mode == Mode::Live {
        return Err(BybitOrderError::policy_rejected(
            "bybit_live_mode_forbidden",
        ));
    }
    if policy.revoked {
        return Err(BybitOrderError::policy_rejected("policy_revoked"));
    }
    if !policy.allow_orders {
        return Err(BybitOrderError::policy_rejected("policy_orders_disallowed"));
    }
    if policy.dry_run {
        return Err(BybitOrderError::policy_rejected("policy_dry_run_active"));
    }
    if policy.generation == 0 {
        return Err(BybitOrderError::policy_rejected(
            "policy_invalid_generation",
        ));
    }
    if now.utc() >= policy.expires_at.utc() {
        return Err(BybitOrderError::policy_rejected("policy_expired"));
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
    guard: &BybitWriteGuard<'_>,
    notional: &BybitNotionalSummary,
) -> Result<(), BybitOrderError> {
    if policy.account_id != guard.intent_key.account_id {
        return Err(BybitOrderError::policy_rejected("policy_account_mismatch"));
    }
    if policy.venue != Venue::Bybit || policy.venue != guard.scope.venue {
        return Err(BybitOrderError::policy_rejected("policy_venue_mismatch"));
    }
    if policy.market != guard.scope.market {
        return Err(BybitOrderError::policy_rejected("policy_market_mismatch"));
    }
    if policy.product != guard.scope.product {
        return Err(BybitOrderError::policy_rejected("policy_product_mismatch"));
    }
    if policy.mode != guard.scope.mode {
        return Err(BybitOrderError::policy_rejected("policy_mode_mismatch"));
    }
    if notional.check_currency && policy.max_notional.currency() != &notional.currency {
        return Err(BybitOrderError::policy_rejected(
            "policy_notional_currency_mismatch",
        ));
    }
    let max_text = policy.max_notional.amount();
    let Some(max_notional) = parse_strict_decimal(&max_text) else {
        return Err(BybitOrderError::policy_rejected(
            "policy_invalid_max_notional",
        ));
    };
    if max_notional <= Decimal::ZERO {
        return Err(BybitOrderError::policy_rejected(
            "policy_non_positive_max_notional",
        ));
    }
    if notional.notional > max_notional {
        return Err(BybitOrderError::policy_rejected(
            "policy_notional_limit_exceeded",
        ));
    }
    Ok(())
}

fn verify_bybit_approval(
    guard: &BybitWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<ConfirmedIntent, BybitOrderError> {
    let approval = guard.approval;
    if !is_clean_text(&approval.approval_ref) {
        return Err(BybitOrderError::approval_rejected(
            "approval_missing_reference",
        ));
    }
    if &approval.intent_key != guard.intent_key {
        return Err(BybitOrderError::approval_rejected(
            "approval_intent_key_mismatch",
        ));
    }
    if &approval.fingerprint != fingerprint {
        return Err(BybitOrderError::approval_rejected(
            "approval_fingerprint_mismatch",
        ));
    }
    if approval.generation != guard.policy.generation {
        return Err(BybitOrderError::approval_rejected(
            "approval_generation_mismatch",
        ));
    }
    if approval.approved_at.utc() > now.utc() {
        return Err(BybitOrderError::approval_rejected(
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
