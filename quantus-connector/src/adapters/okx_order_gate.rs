//! Two-stage OKX order safety gate: scope/product checks, policy, approval, and sealed grant.
use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

use crate::{
    adapters::{
        okx_auth::is_valid_inst_id,
        okx_order::{OkxOrderError, OkxOrderMarketSpec},
        okx_order_fingerprint::{map_gate_error, NotionalSummary},
    },
    core::{
        is_clean_text, parse_strict_decimal, ConfirmedIntent, Market, Mode, Product, Scope, Venue,
        WritePermit,
    },
    order::{ApprovalRecord, IntentKey, PayloadFingerprint, PolicySnapshot},
};

/// Mandatory safety guard passed to every [`crate::OkxOrderClient`] write method.
#[derive(Debug, Clone, Copy)]
pub struct OkxWriteGuard<'a> {
    pub policy: &'a PolicySnapshot,
    pub approval: &'a ApprovalRecord,
    pub intent_key: &'a IntentKey,
    pub scope: &'a Scope,
}

/// Move-only internal token uniting sealed [`WritePermit`] and [`ConfirmedIntent`] for OKX dispatch.
pub(crate) struct OkxDispatchGrant {
    pub(crate) permit: WritePermit,
    pub(crate) intent: ConfirmedIntent,
}

impl OkxDispatchGrant {
    pub(crate) fn seal(permit: WritePermit, intent: ConfirmedIntent) -> Self {
        Self { permit, intent }
    }
}

pub(crate) fn validate_okx_write_scope(scope: &Scope) -> Result<(), OkxOrderError> {
    if scope.mode == Mode::Live {
        return Err(OkxOrderError::pre_send_rejected("live_mode_forbidden"));
    }
    if scope.venue != Venue::Okx {
        return Err(OkxOrderError::pre_send_rejected("venue_mismatch"));
    }
    if scope.market != Market::Crypto {
        return Err(OkxOrderError::pre_send_rejected("unsupported_market"));
    }
    Ok(())
}

pub(crate) fn validate_order_scope_product(
    scope: &Scope,
    market_spec: &OkxOrderMarketSpec,
) -> Result<(), OkxOrderError> {
    let expected = match market_spec {
        OkxOrderMarketSpec::Spot { .. } => Product::Spot,
        OkxOrderMarketSpec::Swap { .. } => Product::Linear,
    };
    if scope.product != expected {
        return Err(OkxOrderError::pre_send_rejected(
            "okx_scope_product_mismatch",
        ));
    }
    Ok(())
}

pub(crate) fn validate_cancel_scope_product(
    scope: &Scope,
    inst_id: &str,
) -> Result<(), OkxOrderError> {
    if !is_valid_inst_id(inst_id) {
        return Err(OkxOrderError::pre_send_rejected("invalid_okx_inst_id"));
    }
    let expected = if inst_id.ends_with("-SWAP") {
        Product::Linear
    } else {
        Product::Spot
    };
    if scope.product != expected {
        return Err(OkxOrderError::pre_send_rejected(
            "okx_scope_product_mismatch",
        ));
    }
    Ok(())
}

pub(crate) fn validate_guard_identity(guard: &OkxWriteGuard<'_>) -> Result<(), OkxOrderError> {
    guard.intent_key.validate().map_err(map_gate_error)?;
    if guard.scope.account_ref != guard.intent_key.account_id {
        return Err(OkxOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    if !is_clean_text(&guard.scope.request_id) {
        return Err(OkxOrderError::pre_send_rejected("invalid_request_id"));
    }
    Ok(())
}

pub(crate) fn authorize_okx_write(
    guard: &OkxWriteGuard<'_>,
    notional: &NotionalSummary,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<OkxDispatchGrant, OkxOrderError> {
    let permit = verify_okx_policy(guard, notional, now)?;
    let confirmed = verify_okx_approval(guard, fingerprint, now)?;
    verify_okx_token_binding(&permit, &confirmed, guard.scope)?;
    Ok(OkxDispatchGrant::seal(permit, confirmed))
}

pub(crate) fn verify_okx_token_binding(
    permit: &WritePermit,
    confirmed: &ConfirmedIntent,
    scope: &Scope,
) -> Result<(), OkxOrderError> {
    if permit.venue != Venue::Okx {
        return Err(OkxOrderError::policy_rejected("policy_venue_mismatch"));
    }
    if permit.mode == Mode::Live || permit.mode != scope.mode {
        return Err(OkxOrderError::policy_rejected("policy_mode_mismatch"));
    }
    if permit.product != scope.product {
        return Err(OkxOrderError::policy_rejected("policy_product_mismatch"));
    }
    if permit.account_id != confirmed.intent_key.account_id {
        return Err(OkxOrderError::approval_rejected(
            "token_account_binding_mismatch",
        ));
    }
    if permit.generation != confirmed.generation {
        return Err(OkxOrderError::approval_rejected(
            "token_generation_binding_mismatch",
        ));
    }
    Ok(())
}

fn verify_okx_policy(
    guard: &OkxWriteGuard<'_>,
    notional: &NotionalSummary,
    now: UtcInstant,
) -> Result<WritePermit, OkxOrderError> {
    let policy = guard.policy;
    if guard.scope.mode == Mode::Live || policy.mode == Mode::Live {
        return Err(OkxOrderError::policy_rejected("live_mode_forbidden"));
    }
    if policy.revoked {
        return Err(OkxOrderError::policy_rejected("policy_revoked"));
    }
    if !policy.allow_orders {
        return Err(OkxOrderError::policy_rejected("policy_orders_disallowed"));
    }
    if policy.dry_run {
        return Err(OkxOrderError::policy_rejected("policy_dry_run_active"));
    }
    if policy.generation == 0 {
        return Err(OkxOrderError::policy_rejected("policy_invalid_generation"));
    }
    if now.utc() >= policy.expires_at.utc() {
        return Err(OkxOrderError::policy_rejected("policy_expired"));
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
    guard: &OkxWriteGuard<'_>,
    notional: &NotionalSummary,
) -> Result<(), OkxOrderError> {
    if policy.account_id != guard.intent_key.account_id {
        return Err(OkxOrderError::policy_rejected("policy_account_mismatch"));
    }
    if policy.venue != Venue::Okx || policy.venue != guard.scope.venue {
        return Err(OkxOrderError::policy_rejected("policy_venue_mismatch"));
    }
    if policy.market != guard.scope.market {
        return Err(OkxOrderError::policy_rejected("policy_market_mismatch"));
    }
    if policy.product != guard.scope.product {
        return Err(OkxOrderError::policy_rejected("policy_product_mismatch"));
    }
    if policy.mode != guard.scope.mode {
        return Err(OkxOrderError::policy_rejected("policy_mode_mismatch"));
    }
    if notional.check_currency && policy.max_notional.currency() != &notional.currency {
        return Err(OkxOrderError::policy_rejected(
            "policy_notional_currency_mismatch",
        ));
    }
    let max_text = policy.max_notional.amount();
    let Some(max_notional) = parse_strict_decimal(&max_text) else {
        return Err(OkxOrderError::policy_rejected(
            "policy_invalid_max_notional",
        ));
    };
    if max_notional <= Decimal::ZERO {
        return Err(OkxOrderError::policy_rejected(
            "policy_non_positive_max_notional",
        ));
    }
    if notional.notional > max_notional {
        return Err(OkxOrderError::policy_rejected(
            "policy_notional_limit_exceeded",
        ));
    }
    Ok(())
}

fn verify_okx_approval(
    guard: &OkxWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<ConfirmedIntent, OkxOrderError> {
    let approval = guard.approval;
    if !is_clean_text(&approval.approval_ref) {
        return Err(OkxOrderError::approval_rejected(
            "approval_missing_reference",
        ));
    }
    if &approval.intent_key != guard.intent_key {
        return Err(OkxOrderError::approval_rejected(
            "approval_intent_key_mismatch",
        ));
    }
    if &approval.fingerprint != fingerprint {
        return Err(OkxOrderError::approval_rejected(
            "approval_fingerprint_mismatch",
        ));
    }
    if approval.generation != guard.policy.generation {
        return Err(OkxOrderError::approval_rejected(
            "approval_generation_mismatch",
        ));
    }
    if approval.approved_at.utc() > now.utc() {
        return Err(OkxOrderError::approval_rejected(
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
