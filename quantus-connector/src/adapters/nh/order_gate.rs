//! Two-stage NH double-evidence write gate: policy + approval verification and sealed grant.
use qb_types::{time::UtcInstant, Currency};
use rust_decimal::Decimal;

use crate::{
    adapters::nh::{errors::NhOrderError, read_parse::normalize_input_symbol},
    core::{is_clean_text, parse_strict_decimal, ConfirmedIntent, Mode, Scope, Venue, WritePermit},
    order::{ApprovalRecord, IntentKey, OrderSide, PayloadFingerprint, PolicySnapshot},
};

/// Mandatory double-evidence guard required by every [`crate::NhOrderClient`] write method.
#[derive(Debug, Clone, Copy)]
pub struct NhWriteGuard<'a> {
    pub policy: &'a PolicySnapshot,
    pub approval: &'a ApprovalRecord,
    pub intent_key: &'a IntentKey,
    pub scope: &'a Scope,
}

/// Move-only sealed dispatch grant uniting verified [`WritePermit`] and [`ConfirmedIntent`].
pub(crate) struct NhDispatchGrant {
    pub(crate) permit: WritePermit,
    pub(crate) confirmed: ConfirmedIntent,
}

impl NhDispatchGrant {
    fn seal(permit: WritePermit, confirmed: ConfirmedIntent) -> Self {
        Self { permit, confirmed }
    }
}

/// Validates guard identity fields (`intent_key`, `account_ref`, `request_id`, symbol, side).
pub(crate) fn validate_nh_guard_identity(
    guard: &NhWriteGuard<'_>,
    norm_symbol: &str,
    expected_side: Option<OrderSide>,
) -> Result<(), NhOrderError> {
    guard
        .intent_key
        .validate()
        .map_err(NhOrderError::from_gate_error)?;
    if guard.scope.account_ref != guard.intent_key.account_id {
        return Err(NhOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    if !is_clean_text(&guard.scope.request_id) {
        return Err(NhOrderError::pre_send_rejected("invalid_request_id"));
    }
    let Some(intent_sym) =
        normalize_input_symbol(guard.scope.market, &guard.intent_key.instrument_id)
    else {
        return Err(NhOrderError::pre_send_rejected("nh_invalid_intent_symbol"));
    };
    if intent_sym != norm_symbol {
        return Err(NhOrderError::pre_send_rejected("nh_intent_symbol_mismatch"));
    }
    if let Some(side) = expected_side {
        if guard.intent_key.side != side {
            return Err(NhOrderError::pre_send_rejected("nh_intent_side_mismatch"));
        }
    }
    Ok(())
}

/// Verifies policy snapshot, approval fingerprint, and token binding, returning a sealed grant.
pub(crate) fn authorize_nh_write(
    guard: &NhWriteGuard<'_>,
    notional: Decimal,
    currency: &Currency,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<NhDispatchGrant, NhOrderError> {
    let permit = verify_nh_policy(guard, notional, currency, now)?;
    let confirmed = verify_nh_approval(guard, fingerprint, now)?;
    verify_nh_token_binding(&permit, &confirmed, guard.scope)?;
    Ok(NhDispatchGrant::seal(permit, confirmed))
}

/// Final pre-send verification of the move-consumed dispatch grant right before wire dispatch.
pub(crate) fn verify_grant_before_send(
    grant: &NhDispatchGrant,
    scope: &Scope,
) -> Result<(), NhOrderError> {
    verify_nh_token_binding(&grant.permit, &grant.confirmed, scope)
}

fn verify_nh_policy(
    guard: &NhWriteGuard<'_>,
    notional: Decimal,
    currency: &Currency,
    now: UtcInstant,
) -> Result<WritePermit, NhOrderError> {
    let policy = guard.policy;
    if guard.scope.mode == Mode::Live || policy.mode == Mode::Live {
        return Err(NhOrderError::policy_rejected("nh_live_mode_forbidden"));
    }
    if policy.revoked {
        return Err(NhOrderError::policy_rejected("policy_revoked"));
    }
    if !policy.allow_orders {
        return Err(NhOrderError::policy_rejected("policy_orders_disallowed"));
    }
    if policy.dry_run {
        return Err(NhOrderError::policy_rejected("policy_dry_run_active"));
    }
    if policy.generation == 0 {
        return Err(NhOrderError::policy_rejected("policy_invalid_generation"));
    }
    if now.utc() >= policy.expires_at.utc() {
        return Err(NhOrderError::policy_rejected("policy_expired"));
    }
    verify_policy_scope_and_notional(policy, guard, notional, currency)?;
    Ok(WritePermit::new_sealed(
        policy.account_id.clone(),
        policy.venue,
        policy.market,
        policy.product,
        policy.mode,
        policy.generation,
    ))
}

fn verify_policy_scope_and_notional(
    policy: &PolicySnapshot,
    guard: &NhWriteGuard<'_>,
    notional: Decimal,
    currency: &Currency,
) -> Result<(), NhOrderError> {
    if policy.account_id != guard.intent_key.account_id {
        return Err(NhOrderError::policy_rejected("policy_account_mismatch"));
    }
    if policy.venue != Venue::Nh || policy.venue != guard.scope.venue {
        return Err(NhOrderError::policy_rejected("policy_venue_mismatch"));
    }
    if policy.market != guard.scope.market {
        return Err(NhOrderError::policy_rejected("policy_market_mismatch"));
    }
    if policy.product != guard.scope.product {
        return Err(NhOrderError::policy_rejected("policy_product_mismatch"));
    }
    if policy.mode != guard.scope.mode {
        return Err(NhOrderError::policy_rejected("policy_mode_mismatch"));
    }
    if policy.max_notional.currency() != currency {
        return Err(NhOrderError::policy_rejected(
            "policy_notional_currency_mismatch",
        ));
    }
    let Some(max_notional) = parse_strict_decimal(&policy.max_notional.amount()) else {
        return Err(NhOrderError::policy_rejected("policy_invalid_max_notional"));
    };
    if max_notional <= Decimal::ZERO {
        return Err(NhOrderError::policy_rejected(
            "policy_non_positive_max_notional",
        ));
    }
    if notional > max_notional {
        return Err(NhOrderError::policy_rejected(
            "policy_notional_limit_exceeded",
        ));
    }
    Ok(())
}

fn verify_nh_approval(
    guard: &NhWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<ConfirmedIntent, NhOrderError> {
    let approval = guard.approval;
    if !is_clean_text(&approval.approval_ref) {
        return Err(NhOrderError::approval_rejected(
            "approval_missing_reference",
        ));
    }
    if &approval.intent_key != guard.intent_key {
        return Err(NhOrderError::approval_rejected(
            "approval_intent_key_mismatch",
        ));
    }
    if &approval.fingerprint != fingerprint {
        return Err(NhOrderError::approval_rejected(
            "approval_fingerprint_mismatch",
        ));
    }
    if approval.generation != guard.policy.generation {
        return Err(NhOrderError::approval_rejected(
            "approval_generation_mismatch",
        ));
    }
    if approval.approved_at.utc() > now.utc() {
        return Err(NhOrderError::approval_rejected(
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

fn verify_nh_token_binding(
    permit: &WritePermit,
    confirmed: &ConfirmedIntent,
    scope: &Scope,
) -> Result<(), NhOrderError> {
    if permit.venue != Venue::Nh {
        return Err(NhOrderError::policy_rejected("policy_venue_mismatch"));
    }
    if permit.mode == Mode::Live {
        return Err(NhOrderError::policy_rejected("nh_live_mode_forbidden"));
    }
    if permit.mode != scope.mode || permit.market != scope.market || permit.product != scope.product
    {
        return Err(NhOrderError::policy_rejected("policy_scope_mismatch"));
    }
    if permit.account_id != confirmed.intent_key.account_id {
        return Err(NhOrderError::approval_rejected(
            "token_account_binding_mismatch",
        ));
    }
    if permit.generation != confirmed.generation {
        return Err(NhOrderError::approval_rejected(
            "token_generation_binding_mismatch",
        ));
    }
    Ok(())
}
