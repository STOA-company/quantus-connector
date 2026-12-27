//! Two-stage Kiwoom write gate: double-evidence verification, sealed dispatch grant, and atomic ledger claim.
use qb_types::{time::UtcInstant, Currency, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::kiwoom::{
        errors::KiwoomOrderError, parse::normalize_input_symbol, types::CanonicalWriteRoute,
    },
    core::{is_clean_text, parse_strict_decimal, ConfirmedIntent, Mode, Scope, Venue, WritePermit},
    order::{
        ApprovalRecord, ClaimDecision, ClaimRequest, IntentKey, LedgerRecord, OrderLedgerPort,
        OrderSide, PayloadFingerprint, PolicySnapshot,
    },
    order_gate::PayloadConflict,
};

/// Mandatory double-evidence guard passed to every `KiwoomOrderClient` write method.
#[derive(Debug, Clone, Copy)]
pub struct KiwoomWriteGuard<'a> {
    pub policy: &'a PolicySnapshot,
    pub approval: &'a ApprovalRecord,
    pub intent_key: &'a IntentKey,
    pub scope: &'a Scope,
}

/// Move-only sealed dispatch grant uniting verified [`WritePermit`], [`ConfirmedIntent`],
/// and [`CanonicalWriteRoute`]. Cannot be cloned, forged, or constructed externally.
pub(crate) struct KiwoomDispatchGrant {
    pub(crate) permit: WritePermit,
    pub(crate) confirmed: ConfirmedIntent,
    pub(crate) route: CanonicalWriteRoute,
}

impl KiwoomDispatchGrant {
    fn seal(permit: WritePermit, confirmed: ConfirmedIntent, route: CanonicalWriteRoute) -> Self {
        Self {
            permit,
            confirmed,
            route,
        }
    }
}

pub(crate) enum KiwoomClaimSlot {
    Acquired(u64),
    Existing(Box<LedgerRecord>),
}

/// Verifies `intent_key.validate()`, `account_ref`, `request_id`, `symbol`, and (for new orders) `side`.
pub(crate) fn validate_kiwoom_guard_identity(
    guard: &KiwoomWriteGuard<'_>,
    norm_symbol: &str,
    expected_side: Option<OrderSide>,
) -> Result<(), KiwoomOrderError> {
    guard
        .intent_key
        .validate()
        .map_err(KiwoomOrderError::from_gate_error)?;
    if guard.scope.account_ref != guard.intent_key.account_id {
        return Err(KiwoomOrderError::pre_send_rejected(
            "scope_intent_account_mismatch",
        ));
    }
    if !is_clean_text(&guard.scope.request_id) {
        return Err(KiwoomOrderError::pre_send_rejected("invalid_request_id"));
    }
    let Some(intent_sym) =
        normalize_input_symbol(guard.scope.market, &guard.intent_key.instrument_id)
    else {
        return Err(KiwoomOrderError::pre_send_rejected(
            "kiwoom_invalid_intent_symbol",
        ));
    };
    if intent_sym != norm_symbol {
        return Err(KiwoomOrderError::pre_send_rejected(
            "kiwoom_intent_symbol_mismatch",
        ));
    }
    if let Some(side) = expected_side {
        if guard.intent_key.side != side {
            return Err(KiwoomOrderError::pre_send_rejected(
                "kiwoom_intent_side_mismatch",
            ));
        }
    }
    Ok(())
}

/// Layer 4 authorization: verifies policy, approval, and token binding, sealing a `KiwoomDispatchGrant`.
pub(crate) fn authorize_kiwoom_write(
    guard: &KiwoomWriteGuard<'_>,
    route: CanonicalWriteRoute,
    notional: Decimal,
    currency: &Currency,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<KiwoomDispatchGrant, KiwoomOrderError> {
    let permit = verify_kiwoom_policy(guard, notional, currency, now)?;
    let confirmed = verify_kiwoom_approval(guard, fingerprint, now)?;
    verify_kiwoom_token_binding(&permit, &confirmed, guard.scope)?;
    Ok(KiwoomDispatchGrant::seal(permit, confirmed, route))
}

/// Layer 5 pre-send verification of the move-consumed dispatch grant.
pub(crate) fn verify_grant_before_send(
    grant: &KiwoomDispatchGrant,
    scope: &Scope,
) -> Result<(), KiwoomOrderError> {
    verify_kiwoom_token_binding(&grant.permit, &grant.confirmed, scope)
}

fn verify_kiwoom_policy(
    guard: &KiwoomWriteGuard<'_>,
    notional: Decimal,
    currency: &Currency,
    now: UtcInstant,
) -> Result<WritePermit, KiwoomOrderError> {
    let policy = guard.policy;
    if guard.scope.mode == Mode::Live || policy.mode == Mode::Live {
        return Err(KiwoomOrderError::policy_rejected(
            "kiwoom_live_mode_forbidden",
        ));
    }
    if policy.revoked {
        return Err(KiwoomOrderError::policy_rejected("policy_revoked"));
    }
    if !policy.allow_orders {
        return Err(KiwoomOrderError::policy_rejected(
            "policy_orders_disallowed",
        ));
    }
    if policy.dry_run {
        return Err(KiwoomOrderError::policy_rejected("policy_dry_run_active"));
    }
    if policy.generation == 0 {
        return Err(KiwoomOrderError::policy_rejected(
            "policy_invalid_generation",
        ));
    }
    if now.utc() >= policy.expires_at.utc() {
        return Err(KiwoomOrderError::policy_rejected("policy_expired"));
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
    guard: &KiwoomWriteGuard<'_>,
    notional: Decimal,
    currency: &Currency,
) -> Result<(), KiwoomOrderError> {
    if policy.account_id != guard.intent_key.account_id {
        return Err(KiwoomOrderError::policy_rejected("policy_account_mismatch"));
    }
    if policy.venue != Venue::Kiwoom || policy.venue != guard.scope.venue {
        return Err(KiwoomOrderError::policy_rejected("policy_venue_mismatch"));
    }
    if policy.market != guard.scope.market {
        return Err(KiwoomOrderError::policy_rejected("policy_market_mismatch"));
    }
    if policy.product != guard.scope.product {
        return Err(KiwoomOrderError::policy_rejected("policy_product_mismatch"));
    }
    if policy.mode != guard.scope.mode {
        return Err(KiwoomOrderError::policy_rejected("policy_mode_mismatch"));
    }
    if policy.max_notional.currency() != currency {
        return Err(KiwoomOrderError::policy_rejected(
            "policy_notional_currency_mismatch",
        ));
    }
    let Some(max_notional) = parse_strict_decimal(&policy.max_notional.amount()) else {
        return Err(KiwoomOrderError::policy_rejected(
            "policy_invalid_max_notional",
        ));
    };
    if max_notional <= Decimal::ZERO {
        return Err(KiwoomOrderError::policy_rejected(
            "policy_non_positive_max_notional",
        ));
    }
    if notional > max_notional {
        return Err(KiwoomOrderError::policy_rejected(
            "policy_notional_limit_exceeded",
        ));
    }
    Ok(())
}

fn verify_kiwoom_approval(
    guard: &KiwoomWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    now: UtcInstant,
) -> Result<ConfirmedIntent, KiwoomOrderError> {
    let approval = guard.approval;
    if !is_clean_text(&approval.approval_ref) {
        return Err(KiwoomOrderError::approval_rejected(
            "approval_missing_reference",
        ));
    }
    if &approval.intent_key != guard.intent_key {
        return Err(KiwoomOrderError::approval_rejected(
            "approval_intent_key_mismatch",
        ));
    }
    if &approval.fingerprint != fingerprint {
        return Err(KiwoomOrderError::approval_rejected(
            "approval_fingerprint_mismatch",
        ));
    }
    if approval.generation != guard.policy.generation {
        return Err(KiwoomOrderError::approval_rejected(
            "approval_generation_mismatch",
        ));
    }
    if approval.approved_at.utc() > now.utc() {
        return Err(KiwoomOrderError::approval_rejected(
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

fn verify_kiwoom_token_binding(
    permit: &WritePermit,
    confirmed: &ConfirmedIntent,
    scope: &Scope,
) -> Result<(), KiwoomOrderError> {
    if permit.venue != Venue::Kiwoom {
        return Err(KiwoomOrderError::policy_rejected("policy_venue_mismatch"));
    }
    if permit.mode == Mode::Live {
        return Err(KiwoomOrderError::policy_rejected(
            "kiwoom_live_mode_forbidden",
        ));
    }
    if permit.mode != scope.mode || permit.market != scope.market || permit.product != scope.product
    {
        return Err(KiwoomOrderError::policy_rejected("policy_scope_mismatch"));
    }
    if permit.account_id != confirmed.intent_key.account_id {
        return Err(KiwoomOrderError::approval_rejected(
            "token_account_binding_mismatch",
        ));
    }
    if permit.generation != confirmed.generation {
        return Err(KiwoomOrderError::approval_rejected(
            "token_generation_binding_mismatch",
        ));
    }
    Ok(())
}

pub(crate) async fn claim_kiwoom_intent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    guard: &KiwoomWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    client_order_id: &str,
    requested_qty: &Qty,
    order_currency: &Currency,
    claimed_at: UtcInstant,
) -> Result<KiwoomClaimSlot, KiwoomOrderError> {
    let claim = ClaimRequest {
        intent_key: guard.intent_key.clone(),
        fingerprint: fingerprint.clone(),
        client_order_id: client_order_id.to_owned(),
        requested_qty: requested_qty.clone(),
        order_currency: order_currency.clone(),
        generation: guard.policy.generation,
        claimed_at,
    };
    resolve_claim(&claim, ledger.claim_sending(&claim).await)
}

pub(super) fn resolve_claim(
    claim: &ClaimRequest,
    result: Result<ClaimDecision, crate::LedgerError>,
) -> Result<KiwoomClaimSlot, KiwoomOrderError> {
    match result {
        Ok(ClaimDecision::Claimed { attempt_id }) => Ok(KiwoomClaimSlot::Acquired(attempt_id)),
        Ok(ClaimDecision::AlreadyClaimed(record)) => Ok(KiwoomClaimSlot::Existing(record)),
        Ok(ClaimDecision::Conflict {
            existing_fingerprint,
        }) => Err(KiwoomOrderError::Conflict(Box::new(PayloadConflict {
            intent_key: claim.intent_key.clone(),
            existing_fingerprint,
            requested_fingerprint: claim.fingerprint.clone(),
        }))),
        Ok(ClaimDecision::GenerationMismatch { expected, actual }) => {
            Err(KiwoomOrderError::policy_rejected(format!(
                "ledger_generation_mismatch_expected_{expected}_actual_{actual}"
            )))
        }
        Err(err) => Err(KiwoomOrderError::ledger_unavailable(err.reason)),
    }
}

pub(crate) async fn check_existing_kiwoom_intent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    intent_key: &IntentKey,
    fingerprint: &PayloadFingerprint,
) -> Result<Option<Box<LedgerRecord>>, KiwoomOrderError> {
    match ledger.load_record(intent_key).await {
        Ok(Some(existing)) => {
            if &existing.fingerprint == fingerprint {
                Ok(Some(Box::new(existing)))
            } else {
                Err(KiwoomOrderError::Conflict(Box::new(PayloadConflict {
                    intent_key: intent_key.clone(),
                    existing_fingerprint: existing.fingerprint,
                    requested_fingerprint: fingerprint.clone(),
                })))
            }
        }
        Ok(None) => Ok(None),
        Err(err) => Err(KiwoomOrderError::ledger_unavailable(err.reason)),
    }
}
