//! Meritz `OrderLedgerPort` atomic claim, idempotency precheck, and original-order verification.
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

use qb_types::{
    time::{Clock, UtcInstant},
    Currency, Qty,
};

use crate::{
    adapters::meritz::{
        order_gate::MeritzWriteGuard,
        parse::{normalize_input_symbol, parse_meritz_order_no_str},
        reconcile_snapshot::prior_record_vendor_id,
        write_errors::MeritzOrderError,
    },
    core::Scope,
    order::{
        AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerRecord, OrderLedgerPort,
        OrderSide, PayloadFingerprint,
    },
    order_gate::PayloadConflict,
    reconcile::ReconcileStatus,
    CancelAttributionMode, CancelClaimRequest, CancelLedgerPort, LedgerError,
};

/// Process-local account freeze registry engaged when both primary and fallback `record_outcome` fail.
pub(crate) type LocalFrozenAccounts = Arc<Mutex<BTreeSet<String>>>;

pub(crate) const MERITZ_RECORD_OUTCOME_FALLBACK_REASON: &str =
    "meritz_record_outcome_persist_failed";
pub(crate) const MERITZ_LOCAL_FREEZE_REASON: &str =
    "meritz_account_frozen_after_outcome_persist_failure";

pub(crate) fn ensure_account_not_locally_frozen(
    frozen: &LocalFrozenAccounts,
    scope_account: &str,
    intent_account: &str,
) -> Result<(), MeritzOrderError> {
    let is_frozen = match frozen.lock() {
        Ok(guard) => guard.contains(scope_account) || guard.contains(intent_account),
        Err(_) => true,
    };
    if is_frozen {
        return Err(MeritzOrderError::ledger_unavailable(
            MERITZ_LOCAL_FREEZE_REASON,
        ));
    }
    Ok(())
}

pub(crate) fn freeze_account_locally(frozen: &LocalFrozenAccounts, account_ref: &str) {
    match frozen.lock() {
        Ok(mut guard) => {
            guard.insert(account_ref.to_owned());
        }
        Err(mut poisoned) => {
            poisoned.get_mut().insert(account_ref.to_owned());
        }
    }
}

pub(crate) async fn persist_unknown_fallback_or_freeze<L, C>(
    ledger: &L,
    intent_key: &IntentKey,
    attempt_id: u64,
    observed_at: UtcInstant,
    clock: &C,
    locally_frozen_accounts: &LocalFrozenAccounts,
) -> Option<Box<LedgerRecord>>
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let fallback = AttemptOutcome::Unknown {
        reason: MERITZ_RECORD_OUTCOME_FALLBACK_REASON.to_owned(),
        observed_at: clock.now().unwrap_or(observed_at),
    };
    match ledger
        .record_outcome(intent_key, attempt_id, &fallback)
        .await
    {
        Ok(record) => Some(Box::new(record)),
        Err(_) => {
            freeze_account_locally(locally_frozen_accounts, &intent_key.account_id);
            None
        }
    }
}

/// Immutable PG16 `client_order_id` prefix structurally tagging Meritz cancel intents.
pub(crate) const MERITZ_CANCEL_CLIENT_ID_PREFIX: &str = "meritz-cxl-";
/// Distinct `vendor_id` prefix separating cancel acknowledgements from original orders.
pub(crate) const MERITZ_CANCEL_VENDOR_ID_PREFIX: &str = "cancel:";

/// Builds an immutable `client_order_id` structurally binding a cancel intent to its target
/// canonical original order number (`meritz-cxl-<orig_no>-<intent_cid>`).
pub(crate) fn meritz_cancel_client_order_id(
    canonical_orig_id: &str,
    intent_key: &IntentKey,
) -> String {
    format!(
        "{MERITZ_CANCEL_CLIENT_ID_PREFIX}{canonical_orig_id}-{}",
        intent_key.client_order_id()
    )
}

/// Extracts `(orig_no_u64, canonical_orig_id)` from an immutable `"meritz-cxl-"` cancel tag.
pub(crate) fn parse_meritz_cancel_client_order_id(client_order_id: &str) -> Option<(u64, String)> {
    let rest = client_order_id.strip_prefix(MERITZ_CANCEL_CLIENT_ID_PREFIX)?;
    let (orig_part, suffix) = rest.split_once('-')?;
    if !suffix.starts_with("qb") || suffix.len() != 32 {
        return None;
    }
    parse_meritz_order_no_str(orig_part)
}

/// Returns `true` when `record` represents a cancel intent (by immutable `"meritz-cxl-"` tag
/// or `"cancel:"` vendor ID prefix), blocking cancel intents from acting as original orders.
pub(crate) fn is_meritz_cancel_intent_record(record: &LedgerRecord) -> bool {
    record
        .client_order_id
        .starts_with(MERITZ_CANCEL_CLIENT_ID_PREFIX)
        || prior_record_vendor_id(record)
            .is_some_and(|vendor| vendor.starts_with(MERITZ_CANCEL_VENDOR_ID_PREFIX))
}

pub(crate) enum MeritzClaimSlot {
    Acquired(u64),
    Existing(Box<LedgerRecord>),
}

pub(crate) fn meritz_claim(
    guard: &MeritzWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    client_order_id: &str,
    requested_qty: &Qty,
    order_currency: &Currency,
    claimed_at: UtcInstant,
) -> ClaimRequest {
    ClaimRequest {
        intent_key: guard.intent_key.clone(),
        fingerprint: fingerprint.clone(),
        client_order_id: client_order_id.to_owned(),
        requested_qty: requested_qty.clone(),
        order_currency: order_currency.clone(),
        generation: guard.policy.generation,
        claimed_at,
    }
}

pub(crate) async fn claim_meritz_intent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    guard: &MeritzWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    client_order_id: &str,
    requested_qty: &Qty,
    order_currency: &Currency,
    claimed_at: UtcInstant,
) -> Result<MeritzClaimSlot, MeritzOrderError> {
    let claim = meritz_claim(
        guard,
        fingerprint,
        client_order_id,
        requested_qty,
        order_currency,
        claimed_at,
    );
    map_claim_decision(&claim, ledger.claim_sending(&claim).await)
}

pub(crate) async fn claim_meritz_cancel<L: CancelLedgerPort + ?Sized>(
    ledger: &L,
    guard: &MeritzWriteGuard<'_>,
    request: &super::order::MeritzCancelOrderRequest,
    client_order_id: &str,
    fingerprint: &PayloadFingerprint,
    currency: &Currency,
    claimed_at: UtcInstant,
) -> Result<MeritzClaimSlot, MeritzOrderError> {
    let claim = CancelClaimRequest {
        claim: meritz_claim(
            guard,
            fingerprint,
            client_order_id,
            &request.quantity,
            currency,
            claimed_at,
        ),
        parent_key: request.original_intent_key.clone(),
        attribution_mode: CancelAttributionMode::PerCancel,
        lease_secs: None,
    };
    map_claim_decision(&claim.claim, ledger.claim_cancel_sending(&claim).await)
}

fn map_claim_decision(
    claim: &ClaimRequest,
    decision: Result<ClaimDecision, LedgerError>,
) -> Result<MeritzClaimSlot, MeritzOrderError> {
    match decision {
        Ok(ClaimDecision::Claimed { attempt_id }) => Ok(MeritzClaimSlot::Acquired(attempt_id)),
        Ok(ClaimDecision::AlreadyClaimed(record)) => Ok(MeritzClaimSlot::Existing(record)),
        Ok(ClaimDecision::Conflict {
            existing_fingerprint,
        }) => Err(MeritzOrderError::Conflict(Box::new(PayloadConflict {
            intent_key: claim.intent_key.clone(),
            existing_fingerprint,
            requested_fingerprint: claim.fingerprint.clone(),
        }))),
        Ok(ClaimDecision::GenerationMismatch { expected, actual }) => {
            Err(MeritzOrderError::policy_rejected(format!(
                "ledger_generation_mismatch_expected_{expected}_actual_{actual}"
            )))
        }
        Err(err) => Err(MeritzOrderError::ledger_unavailable(err.reason)),
    }
}

pub(crate) async fn check_existing_meritz_intent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    intent_key: &IntentKey,
    fingerprint: &PayloadFingerprint,
) -> Result<Option<Box<LedgerRecord>>, MeritzOrderError> {
    match ledger.load_record(intent_key).await {
        Ok(Some(existing)) => {
            if &existing.fingerprint == fingerprint {
                Ok(Some(Box::new(existing)))
            } else {
                Err(MeritzOrderError::Conflict(Box::new(PayloadConflict {
                    intent_key: intent_key.clone(),
                    existing_fingerprint: existing.fingerprint,
                    requested_fingerprint: fingerprint.clone(),
                })))
            }
        }
        Ok(None) => Ok(None),
        Err(err) => Err(MeritzOrderError::ledger_unavailable(err.reason)),
    }
}

/// Verifies the target original order exists in `ledger`, belongs to `scope.account_ref`,
/// matches `norm_symbol`, `expected_side` (if provided), and `canonical_order_id`.
pub(crate) async fn verify_original_order_in_ledger<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    original_intent_key: &IntentKey,
    canonical_order_id: &str,
    norm_symbol: &str,
    expected_side: Option<OrderSide>,
) -> Result<OrderSide, MeritzOrderError> {
    let orig = match ledger.load_record(original_intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return Err(MeritzOrderError::pre_send_rejected(
                "meritz_change_original_intent_not_found",
            ));
        }
        Err(err) => return Err(MeritzOrderError::ledger_unavailable(err.reason)),
    };
    if is_meritz_cancel_intent_record(&orig) {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_change_original_is_cancel_intent",
        ));
    }
    if orig.intent_key.account_id != scope.account_ref {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_change_account_mismatch",
        ));
    }
    let Some(orig_sym) = normalize_input_symbol(scope.market, &orig.intent_key.instrument_id)
    else {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_change_invalid_ledger_symbol",
        ));
    };
    if orig_sym != norm_symbol {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_change_symbol_mismatch",
        ));
    }
    if expected_side.is_some_and(|side| orig.intent_key.side != side) {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_change_side_mismatch",
        ));
    }
    if orig
        .reconciled
        .as_ref()
        .is_some_and(|snap| snap.status == ReconcileStatus::Closed)
    {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_change_original_already_closed",
        ));
    }
    let Some((_, orig_canonical)) =
        prior_record_vendor_id(&orig).and_then(parse_meritz_order_no_str)
    else {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_change_order_id_mismatch",
        ));
    };
    if orig_canonical != canonical_order_id {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_change_order_id_mismatch",
        ));
    }
    Ok(orig.intent_key.side)
}
