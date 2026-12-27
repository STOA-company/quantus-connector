//! Double-evidence Binance write gate verifying policy permit, approval fingerprint, and binding.
use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

use crate::{
    adapters::binance::{
        order_fingerprint::map_gate_error, order_outcomes::BinanceOrderError,
        order_validate::BinanceNotionalSummary,
    },
    core::{is_clean_text, parse_strict_decimal, ConfirmedIntent, Mode, Scope, Venue, WritePermit},
    order::{ApprovalRecord, IntentKey, OrderSide, PayloadFingerprint, PolicySnapshot},
};

/// Mandatory double-evidence write guard passed to every [`crate::BinanceOrderClient`] write method.
#[derive(Debug, Clone, Copy)]
pub struct BinanceWriteGuard<'a> {
    pub policy: &'a PolicySnapshot,
    pub approval: &'a ApprovalRecord,
    pub intent_key: &'a IntentKey,
    pub scope: &'a Scope,
}

/// Move-only internal grant sealing [`WritePermit`] and [`ConfirmedIntent`] for Binance dispatch.
pub(crate) struct BinanceDispatchGrant {
    pub(crate) permit: WritePermit,
    pub(crate) intent: ConfirmedIntent,
}

impl BinanceDispatchGrant {
    pub(crate) fn seal(permit: WritePermit, intent: ConfirmedIntent) -> Self {
        Self { permit, intent }
    }
}

pub(crate) fn validate_binance_guard_identity(
    guard: &BinanceWriteGuard<'_>,
    canonical_symbol: &str,
    expected_side: Option<OrderSide>,
) -> Result<(), BinanceOrderError> {
    guard.intent_key.validate().map_err(map_gate_error)?;
    if guard.scope.account_ref != guard.intent_key.account_id {
        return Err(BinanceOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    if !is_clean_text(&guard.scope.request_id) {
        return Err(BinanceOrderError::pre_send_rejected("invalid_request_id"));
    }
    if guard.intent_key.instrument_id != canonical_symbol {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_intent_symbol_mismatch",
        ));
    }
    if let Some(side) = expected_side {
        if guard.intent_key.side != side {
            return Err(BinanceOrderError::pre_send_rejected(
                "binance_intent_side_mismatch",
            ));
        }
    }
    Ok(())
}

pub(crate) fn authorize_binance_write(
    guard: &BinanceWriteGuard<'_>,
    notional: &BinanceNotionalSummary,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<BinanceDispatchGrant, BinanceOrderError> {
    let permit = verify_binance_policy(guard, notional, now)?;
    let confirmed = verify_binance_approval(guard, fingerprint, now)?;
    verify_binance_token_binding(&permit, &confirmed, guard.scope)?;
    Ok(BinanceDispatchGrant::seal(permit, confirmed))
}

pub(crate) fn verify_binance_token_binding(
    permit: &WritePermit,
    confirmed: &ConfirmedIntent,
    scope: &Scope,
) -> Result<(), BinanceOrderError> {
    if permit.venue != Venue::Binance {
        return Err(BinanceOrderError::policy_rejected("policy_venue_mismatch"));
    }
    if permit.mode == Mode::Live {
        return Err(BinanceOrderError::policy_rejected(
            "binance_live_mode_forbidden",
        ));
    }
    if permit.mode != scope.mode {
        return Err(BinanceOrderError::policy_rejected("policy_mode_mismatch"));
    }
    if permit.product != scope.product {
        return Err(BinanceOrderError::policy_rejected(
            "policy_product_mismatch",
        ));
    }
    if permit.account_id != confirmed.intent_key.account_id {
        return Err(BinanceOrderError::approval_rejected(
            "token_account_binding_mismatch",
        ));
    }
    if permit.generation != confirmed.generation {
        return Err(BinanceOrderError::approval_rejected(
            "token_generation_binding_mismatch",
        ));
    }
    Ok(())
}

fn verify_binance_policy(
    guard: &BinanceWriteGuard<'_>,
    notional: &BinanceNotionalSummary,
    now: UtcInstant,
) -> Result<WritePermit, BinanceOrderError> {
    let policy = guard.policy;
    if guard.scope.mode == Mode::Live || policy.mode == Mode::Live {
        return Err(BinanceOrderError::policy_rejected(
            "binance_live_mode_forbidden",
        ));
    }
    if policy.revoked {
        return Err(BinanceOrderError::policy_rejected("policy_revoked"));
    }
    if !policy.allow_orders {
        return Err(BinanceOrderError::policy_rejected(
            "policy_orders_disallowed",
        ));
    }
    if policy.dry_run {
        return Err(BinanceOrderError::policy_rejected("policy_dry_run_active"));
    }
    if policy.generation == 0 {
        return Err(BinanceOrderError::policy_rejected(
            "policy_invalid_generation",
        ));
    }
    if now.utc() >= policy.expires_at.utc() {
        return Err(BinanceOrderError::policy_rejected("policy_expired"));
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
    guard: &BinanceWriteGuard<'_>,
    notional: &BinanceNotionalSummary,
) -> Result<(), BinanceOrderError> {
    if policy.account_id != guard.intent_key.account_id {
        return Err(BinanceOrderError::policy_rejected(
            "policy_account_mismatch",
        ));
    }
    if policy.venue != Venue::Binance || policy.venue != guard.scope.venue {
        return Err(BinanceOrderError::policy_rejected("policy_venue_mismatch"));
    }
    if policy.market != guard.scope.market {
        return Err(BinanceOrderError::policy_rejected("policy_market_mismatch"));
    }
    if policy.product != guard.scope.product {
        return Err(BinanceOrderError::policy_rejected(
            "policy_product_mismatch",
        ));
    }
    if policy.mode != guard.scope.mode {
        return Err(BinanceOrderError::policy_rejected("policy_mode_mismatch"));
    }
    if notional.check_currency && policy.max_notional.currency() != &notional.currency {
        return Err(BinanceOrderError::policy_rejected(
            "policy_notional_currency_mismatch",
        ));
    }
    let max_text = policy.max_notional.amount();
    let Some(max_notional) = parse_strict_decimal(&max_text) else {
        return Err(BinanceOrderError::policy_rejected(
            "policy_invalid_max_notional",
        ));
    };
    if max_notional <= Decimal::ZERO {
        return Err(BinanceOrderError::policy_rejected(
            "policy_non_positive_max_notional",
        ));
    }
    if notional.notional > max_notional {
        return Err(BinanceOrderError::policy_rejected(
            "policy_notional_limit_exceeded",
        ));
    }
    Ok(())
}

fn verify_binance_approval(
    guard: &BinanceWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<ConfirmedIntent, BinanceOrderError> {
    let approval = guard.approval;
    if !is_clean_text(&approval.approval_ref) {
        return Err(BinanceOrderError::approval_rejected(
            "approval_missing_reference",
        ));
    }
    if &approval.intent_key != guard.intent_key {
        return Err(BinanceOrderError::approval_rejected(
            "approval_intent_key_mismatch",
        ));
    }
    if &approval.fingerprint != fingerprint {
        return Err(BinanceOrderError::approval_rejected(
            "approval_fingerprint_mismatch",
        ));
    }
    if approval.generation != guard.policy.generation {
        return Err(BinanceOrderError::approval_rejected(
            "approval_generation_mismatch",
        ));
    }
    if approval.approved_at.utc() > now.utc() {
        return Err(BinanceOrderError::approval_rejected(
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
