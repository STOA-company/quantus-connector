//! Double-evidence Meritz write gate: policy + approval verification and sealed dispatch grant.
use qb_types::{time::UtcInstant, Currency};
use rust_decimal::Decimal;

use crate::{
    adapters::meritz::{parse::normalize_input_symbol, write_errors::MeritzOrderError},
    core::{is_clean_text, parse_strict_decimal, ConfirmedIntent, Mode, Scope, Venue, WritePermit},
    order::{ApprovalRecord, IntentKey, OrderSide, PayloadFingerprint, PolicySnapshot},
};

/// Mandatory double-evidence guard required by every [`crate::MeritzOrderClient`] write method.
#[derive(Debug, Clone, Copy)]
pub struct MeritzWriteGuard<'a> {
    pub policy: &'a PolicySnapshot,
    pub approval: &'a ApprovalRecord,
    pub intent_key: &'a IntentKey,
    pub scope: &'a Scope,
}

/// Move-only sealed dispatch grant uniting verified [`WritePermit`] and [`ConfirmedIntent`].
pub(crate) struct MeritzDispatchGrant {
    pub(crate) permit: WritePermit,
    pub(crate) confirmed: ConfirmedIntent,
}

impl MeritzDispatchGrant {
    fn seal(permit: WritePermit, confirmed: ConfirmedIntent) -> Self {
        Self { permit, confirmed }
    }
}

pub(crate) fn validate_meritz_guard_identity(
    guard: &MeritzWriteGuard<'_>,
    norm_symbol: &str,
    expected_side: Option<OrderSide>,
) -> Result<(), MeritzOrderError> {
    guard
        .intent_key
        .validate()
        .map_err(MeritzOrderError::from_gate_error)?;
    if guard.scope.account_ref != guard.intent_key.account_id {
        return Err(MeritzOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    if !is_clean_text(&guard.scope.request_id) {
        return Err(MeritzOrderError::pre_send_rejected("invalid_request_id"));
    }
    let Some(intent_sym) =
        normalize_input_symbol(guard.scope.market, &guard.intent_key.instrument_id)
    else {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_invalid_intent_symbol",
        ));
    };
    if intent_sym != norm_symbol {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_intent_symbol_mismatch",
        ));
    }
    if let Some(side) = expected_side {
        if guard.intent_key.side != side {
            return Err(MeritzOrderError::pre_send_rejected(
                "meritz_intent_side_mismatch",
            ));
        }
    }
    Ok(())
}

/// Layer 4 double-evidence authorization sealing a move-only `MeritzDispatchGrant`.
pub(crate) fn authorize_meritz_write(
    guard: &MeritzWriteGuard<'_>,
    notional: Decimal,
    currency: &Currency,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<MeritzDispatchGrant, MeritzOrderError> {
    let permit = verify_meritz_policy(guard, notional, currency, now)?;
    let confirmed = verify_meritz_approval(guard, fingerprint, now)?;
    verify_meritz_token_binding(&permit, &confirmed, guard.scope)?;
    Ok(MeritzDispatchGrant::seal(permit, confirmed))
}

/// Layer 5 final pre-send verification of the move-consumed dispatch grant.
pub(crate) fn verify_grant_before_send(
    grant: &MeritzDispatchGrant,
    scope: &Scope,
) -> Result<(), MeritzOrderError> {
    verify_meritz_token_binding(&grant.permit, &grant.confirmed, scope)
}

fn verify_meritz_policy(
    guard: &MeritzWriteGuard<'_>,
    notional: Decimal,
    currency: &Currency,
    now: UtcInstant,
) -> Result<WritePermit, MeritzOrderError> {
    let policy = guard.policy;
    if guard.scope.mode == Mode::Live || policy.mode == Mode::Live {
        return Err(MeritzOrderError::policy_rejected(
            "meritz_live_mode_blocked",
        ));
    }
    if policy.revoked {
        return Err(MeritzOrderError::policy_rejected("policy_revoked"));
    }
    if !policy.allow_orders {
        return Err(MeritzOrderError::policy_rejected(
            "policy_orders_disallowed",
        ));
    }
    if policy.dry_run {
        return Err(MeritzOrderError::policy_rejected("policy_dry_run_active"));
    }
    if policy.generation == 0 {
        return Err(MeritzOrderError::policy_rejected(
            "policy_invalid_generation",
        ));
    }
    if now.utc() >= policy.expires_at.utc() {
        return Err(MeritzOrderError::policy_rejected("policy_expired"));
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
    guard: &MeritzWriteGuard<'_>,
    notional: Decimal,
    currency: &Currency,
) -> Result<(), MeritzOrderError> {
    if policy.account_id != guard.intent_key.account_id {
        return Err(MeritzOrderError::policy_rejected("policy_account_mismatch"));
    }
    if policy.venue != Venue::Meritz || policy.venue != guard.scope.venue {
        return Err(MeritzOrderError::policy_rejected("policy_venue_mismatch"));
    }
    if policy.market != guard.scope.market {
        return Err(MeritzOrderError::policy_rejected("policy_market_mismatch"));
    }
    if policy.product != guard.scope.product {
        return Err(MeritzOrderError::policy_rejected("policy_product_mismatch"));
    }
    if policy.mode != guard.scope.mode {
        return Err(MeritzOrderError::policy_rejected("policy_mode_mismatch"));
    }
    if policy.max_notional.currency() != currency {
        return Err(MeritzOrderError::policy_rejected(
            "policy_notional_currency_mismatch",
        ));
    }
    let Some(max_notional) = parse_strict_decimal(&policy.max_notional.amount()) else {
        return Err(MeritzOrderError::policy_rejected(
            "policy_invalid_max_notional",
        ));
    };
    if max_notional <= Decimal::ZERO {
        return Err(MeritzOrderError::policy_rejected(
            "policy_non_positive_max_notional",
        ));
    }
    if notional > max_notional {
        return Err(MeritzOrderError::policy_rejected(
            "policy_notional_limit_exceeded",
        ));
    }
    Ok(())
}

fn verify_meritz_approval(
    guard: &MeritzWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<ConfirmedIntent, MeritzOrderError> {
    let approval = guard.approval;
    if !is_clean_text(&approval.approval_ref) {
        return Err(MeritzOrderError::approval_rejected(
            "approval_missing_reference",
        ));
    }
    if &approval.intent_key != guard.intent_key {
        return Err(MeritzOrderError::approval_rejected(
            "approval_intent_key_mismatch",
        ));
    }
    if &approval.fingerprint != fingerprint {
        return Err(MeritzOrderError::approval_rejected(
            "approval_fingerprint_mismatch",
        ));
    }
    if approval.generation != guard.policy.generation {
        return Err(MeritzOrderError::approval_rejected(
            "approval_generation_mismatch",
        ));
    }
    if approval.approved_at.utc() > now.utc() {
        return Err(MeritzOrderError::approval_rejected(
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

fn verify_meritz_token_binding(
    permit: &WritePermit,
    confirmed: &ConfirmedIntent,
    scope: &Scope,
) -> Result<(), MeritzOrderError> {
    if permit.venue != Venue::Meritz {
        return Err(MeritzOrderError::policy_rejected("policy_venue_mismatch"));
    }
    if permit.mode == Mode::Live {
        return Err(MeritzOrderError::policy_rejected(
            "meritz_live_mode_blocked",
        ));
    }
    if permit.mode != scope.mode || permit.market != scope.market || permit.product != scope.product
    {
        return Err(MeritzOrderError::policy_rejected("policy_scope_mismatch"));
    }
    if permit.account_id != confirmed.intent_key.account_id {
        return Err(MeritzOrderError::approval_rejected(
            "token_account_binding_mismatch",
        ));
    }
    if permit.generation != confirmed.generation {
        return Err(MeritzOrderError::approval_rejected(
            "token_generation_binding_mismatch",
        ));
    }
    Ok(())
}
