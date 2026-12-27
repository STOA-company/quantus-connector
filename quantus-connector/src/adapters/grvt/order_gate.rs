//! GRVT double-evidence order gate: scope/link binding, policy + approval verification, and grant.
use qb_types::time::UtcInstant;
use rust_decimal::Decimal;

use crate::{
    adapters::grvt::{
        connect_types::{GrvtLinkRecord, GrvtLinkStatus, GrvtLinkStorePort},
        env::{grvt_normalize_address, GrvtEnv},
        order::GrvtOrderError,
        order_fingerprint::map_gate_error,
        signing::GRVT_PERMISSION_TRADE,
    },
    core::{
        is_clean_text, parse_strict_decimal, ConfirmedIntent, Market, Mode, Product, Scope, Venue,
        WritePermit,
    },
    order::{ApprovalRecord, IntentKey, PayloadFingerprint, PolicySnapshot},
};

/// Mandatory double-evidence write guard passed to every [`crate::GrvtOrderClient`] write method.
#[derive(Debug, Clone, Copy)]
pub struct GrvtWriteGuard<'a> {
    pub policy: &'a PolicySnapshot,
    pub approval: &'a ApprovalRecord,
    pub intent_key: &'a IntentKey,
    pub scope: &'a Scope,
}

/// Sealed move-only internal grant combining [`WritePermit`] and [`ConfirmedIntent`].
pub(crate) struct GrvtDispatchGrant {
    pub(crate) permit: WritePermit,
    pub(crate) intent: ConfirmedIntent,
}

pub(crate) struct GrvtLinkExpectation<'a> {
    pub(crate) env: GrvtEnv,
    pub(crate) sub_account_id: &'a str,
    pub(crate) builder_account_id: &'a str,
    pub(crate) signer_address: &'a str,
}

pub(crate) fn validate_grvt_write_scope(scope: &Scope, env: GrvtEnv) -> Result<(), GrvtOrderError> {
    let mode_env =
        GrvtEnv::from_non_live_mode(scope.mode).map_err(GrvtOrderError::pre_send_rejected)?;
    if env != GrvtEnv::Testnet || mode_env != env {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_live_mode_forbidden",
        ));
    }
    if scope.venue != Venue::Grvt {
        return Err(GrvtOrderError::pre_send_rejected("venue_mismatch"));
    }
    if scope.market != Market::Crypto {
        return Err(GrvtOrderError::pre_send_rejected("unsupported_market"));
    }
    if scope.product != Product::Linear {
        return Err(GrvtOrderError::pre_send_rejected(
            "unsupported_grvt_product",
        ));
    }
    Ok(())
}

pub(crate) fn validate_grvt_guard_identity(
    guard: &GrvtWriteGuard<'_>,
) -> Result<(), GrvtOrderError> {
    guard.intent_key.validate().map_err(map_gate_error)?;
    if guard.scope.account_ref != guard.intent_key.account_id {
        return Err(GrvtOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    if !is_clean_text(&guard.scope.request_id) {
        return Err(GrvtOrderError::pre_send_rejected("invalid_request_id"));
    }
    Ok(())
}

pub(crate) async fn verify_active_grvt_link<S: GrvtLinkStorePort + ?Sized>(
    links: &S,
    scope: &Scope,
    expect: &GrvtLinkExpectation<'_>,
    now: UtcInstant,
) -> Result<GrvtLinkRecord, GrvtOrderError> {
    if expect.env != GrvtEnv::Testnet {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_live_mode_forbidden",
        ));
    }
    let record = links
        .load_link(&scope.account_ref)
        .await
        .map_err(|err| {
            GrvtOrderError::pre_send_rejected(format!("grvt_link_store_unavailable:{}", err.reason))
        })?
        .ok_or_else(|| GrvtOrderError::pre_send_rejected("grvt_link_not_found"))?;
    if record.status != GrvtLinkStatus::Connected {
        return Err(GrvtOrderError::pre_send_rejected("grvt_link_not_connected"));
    }
    if record.key_expires_at.utc() <= now.utc() {
        return Err(GrvtOrderError::pre_send_rejected("grvt_link_expired"));
    }
    if record.account_ref != scope.account_ref {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_link_account_ref_mismatch",
        ));
    }
    let record_mode_env =
        GrvtEnv::from_non_live_mode(record.mode).map_err(GrvtOrderError::pre_send_rejected)?;
    if record.mode != scope.mode {
        return Err(GrvtOrderError::pre_send_rejected("grvt_link_mode_mismatch"));
    }
    if record.env != GrvtEnv::Testnet || record.env != record_mode_env {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_live_mode_forbidden",
        ));
    }
    if record.env != expect.env {
        return Err(GrvtOrderError::pre_send_rejected("grvt_link_env_mismatch"));
    }
    if record.sub_account_id != expect.sub_account_id {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_link_sub_account_mismatch",
        ));
    }
    if record.permissions != GRVT_PERMISSION_TRADE {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_link_permissions_not_trade",
        ));
    }
    if record.max_futures_fee_rate != 0 || record.max_spot_fee_rate != 0 {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_link_fee_cap_non_zero",
        ));
    }
    if grvt_normalize_address(&record.builder_account_id).as_deref()
        != Some(expect.builder_account_id)
    {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_link_builder_mismatch",
        ));
    }
    if grvt_normalize_address(&record.signer_address).as_deref() != Some(expect.signer_address) {
        return Err(GrvtOrderError::pre_send_rejected(
            "grvt_link_signer_mismatch",
        ));
    }
    Ok(record)
}

pub(crate) fn authorize_grvt_write(
    guard: &GrvtWriteGuard<'_>,
    ref_notional: Decimal,
    bound_notional: Decimal,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<GrvtDispatchGrant, GrvtOrderError> {
    let permit = verify_grvt_policy(guard, ref_notional, bound_notional, now)?;
    let intent = verify_grvt_approval(guard, fingerprint, now)?;
    verify_grvt_token_binding(&permit, &intent, guard.scope)?;
    Ok(GrvtDispatchGrant { permit, intent })
}

pub(crate) fn verify_grvt_token_binding(
    permit: &WritePermit,
    confirmed: &ConfirmedIntent,
    scope: &Scope,
) -> Result<(), GrvtOrderError> {
    if permit.venue != Venue::Grvt {
        return Err(GrvtOrderError::policy_rejected("policy_venue_mismatch"));
    }
    if permit.mode == Mode::Live || permit.mode != scope.mode {
        return Err(GrvtOrderError::policy_rejected("policy_mode_mismatch"));
    }
    if permit.product != Product::Linear || permit.product != scope.product {
        return Err(GrvtOrderError::policy_rejected("policy_product_mismatch"));
    }
    if permit.account_id != confirmed.intent_key.account_id {
        return Err(GrvtOrderError::approval_rejected(
            "token_account_binding_mismatch",
        ));
    }
    if permit.generation != confirmed.generation {
        return Err(GrvtOrderError::approval_rejected(
            "token_generation_binding_mismatch",
        ));
    }
    Ok(())
}

fn verify_grvt_policy(
    guard: &GrvtWriteGuard<'_>,
    ref_notional: Decimal,
    bound_notional: Decimal,
    now: UtcInstant,
) -> Result<WritePermit, GrvtOrderError> {
    let policy = guard.policy;
    if guard.scope.mode == Mode::Live || policy.mode == Mode::Live {
        return Err(GrvtOrderError::policy_rejected("grvt_live_mode_forbidden"));
    }
    if policy.revoked {
        return Err(GrvtOrderError::policy_rejected("policy_revoked"));
    }
    if !policy.allow_orders {
        return Err(GrvtOrderError::policy_rejected("policy_orders_disallowed"));
    }
    if policy.dry_run {
        return Err(GrvtOrderError::policy_rejected("policy_dry_run_active"));
    }
    if policy.generation == 0 {
        return Err(GrvtOrderError::policy_rejected("policy_invalid_generation"));
    }
    if now.utc() >= policy.expires_at.utc() {
        return Err(GrvtOrderError::policy_rejected("policy_expired"));
    }
    verify_policy_scope_and_notional(policy, guard, ref_notional, bound_notional)?;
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
    guard: &GrvtWriteGuard<'_>,
    ref_notional: Decimal,
    bound_notional: Decimal,
) -> Result<(), GrvtOrderError> {
    if policy.account_id != guard.intent_key.account_id {
        return Err(GrvtOrderError::policy_rejected("policy_account_mismatch"));
    }
    if policy.venue != Venue::Grvt || policy.venue != guard.scope.venue {
        return Err(GrvtOrderError::policy_rejected("policy_venue_mismatch"));
    }
    if policy.market != Market::Crypto || policy.market != guard.scope.market {
        return Err(GrvtOrderError::policy_rejected("policy_market_mismatch"));
    }
    if policy.product != Product::Linear || policy.product != guard.scope.product {
        return Err(GrvtOrderError::policy_rejected("policy_product_mismatch"));
    }
    if policy.mode != guard.scope.mode {
        return Err(GrvtOrderError::policy_rejected("policy_mode_mismatch"));
    }
    if policy.max_notional.currency().as_str() != "USDT" {
        return Err(GrvtOrderError::policy_rejected(
            "policy_notional_currency_mismatch",
        ));
    }
    let max_text = policy.max_notional.amount();
    let Some(max_notional) = parse_strict_decimal(&max_text) else {
        return Err(GrvtOrderError::policy_rejected(
            "policy_invalid_max_notional",
        ));
    };
    if max_notional <= Decimal::ZERO {
        return Err(GrvtOrderError::policy_rejected(
            "policy_non_positive_max_notional",
        ));
    }
    if ref_notional > max_notional {
        return Err(GrvtOrderError::policy_rejected(
            "policy_reference_notional_limit_exceeded",
        ));
    }
    if bound_notional > max_notional {
        return Err(GrvtOrderError::policy_rejected(
            "policy_protected_bound_notional_limit_exceeded",
        ));
    }
    Ok(())
}

fn verify_grvt_approval(
    guard: &GrvtWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<ConfirmedIntent, GrvtOrderError> {
    let approval = guard.approval;
    if !is_clean_text(&approval.approval_ref) {
        return Err(GrvtOrderError::approval_rejected(
            "approval_missing_reference",
        ));
    }
    if &approval.intent_key != guard.intent_key {
        return Err(GrvtOrderError::approval_rejected(
            "approval_intent_key_mismatch",
        ));
    }
    if &approval.fingerprint != fingerprint {
        return Err(GrvtOrderError::approval_rejected(
            "approval_fingerprint_mismatch",
        ));
    }
    if approval.generation != guard.policy.generation {
        return Err(GrvtOrderError::approval_rejected(
            "approval_generation_mismatch",
        ));
    }
    if approval.approved_at.utc() > now.utc() {
        return Err(GrvtOrderError::approval_rejected(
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
