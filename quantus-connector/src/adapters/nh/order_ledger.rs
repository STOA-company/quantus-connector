//! Atomic ledger claim, strict original-order cancel check (Core Invariant 3), and single-timestamp
//! outcome recording (Core Invariant 4 — ZERO clock calls after ACK parsing).
use qb_types::{time::UtcInstant, Currency, Qty};

use crate::{
    adapters::nh::{
        errors::NhOrderError,
        order::{NhCancelOrderRequest, NhOrderDispatchOutcome, NhOrderSubmitOutcome},
        order_gate::NhWriteGuard,
        order_parse::{parse_positive_whole_qty, parse_prefixed_order_id},
        order_validate::ValidatedNhCancel,
        read_parse::normalize_input_symbol,
    },
    core::Scope,
    order::{
        AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerError, LedgerRecord,
        LedgerState, OrderLedgerPort, PayloadFingerprint,
    },
    order_gate::PayloadConflict,
    reconcile::ReconcileStatus,
};

/// Immutable `client_order_id` prefix assigned when claiming an NH cancel intent.
pub(crate) const NH_CANCEL_CLIENT_ORDER_PREFIX: &str = "nh-cxl-";

/// Structural `vendor_id` prefix assigned to accepted/reconciled NH cancel ledger records.
pub(crate) const NH_CANCEL_VENDOR_ID_PREFIX: &str = "cancel:";

/// Derives the immutable structural `client_order_id` for an NH cancel intent.
pub(crate) fn nh_cancel_client_order_id(intent_key: &IntentKey) -> String {
    format!(
        "{NH_CANCEL_CLIENT_ORDER_PREFIX}{}",
        intent_key.client_order_id()
    )
}

/// Identifies any NH cancel ledger record purely from immutable structural identifiers
/// (`client_order_id` prefix `"nh-cxl-"` or `vendor_id` prefix `"cancel:"`), never from `reason`.
pub(crate) fn is_nh_cancel_record(record: &LedgerRecord) -> bool {
    record
        .client_order_id
        .starts_with(NH_CANCEL_CLIENT_ORDER_PREFIX)
        || matches!(
            &record.state,
            LedgerState::Accepted { vendor_id, .. }
                if vendor_id.starts_with(NH_CANCEL_VENDOR_ID_PREFIX)
        )
        || record
            .reconciled
            .as_ref()
            .is_some_and(|snap| snap.vendor_id.starts_with(NH_CANCEL_VENDOR_ID_PREFIX))
}

pub(crate) enum NhClaimSlot {
    Acquired(u64),
    Existing(Box<LedgerRecord>),
}

pub(crate) async fn check_existing_nh_intent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    intent_key: &IntentKey,
    fingerprint: &PayloadFingerprint,
) -> Result<Option<Box<LedgerRecord>>, NhOrderError> {
    match ledger.load_record(intent_key).await {
        Ok(Some(existing)) => {
            if &existing.fingerprint == fingerprint {
                Ok(Some(Box::new(existing)))
            } else {
                Err(NhOrderError::Conflict(Box::new(PayloadConflict {
                    intent_key: intent_key.clone(),
                    existing_fingerprint: existing.fingerprint,
                    requested_fingerprint: fingerprint.clone(),
                })))
            }
        }
        Ok(None) => Ok(None),
        Err(err) => Err(NhOrderError::ledger_unavailable(err.reason)),
    }
}

/// Pre-checks the original order in the durable ledger before claiming or sending a cancel POST.
///
/// Core Invariant 3: rejects ANY cancel record (whether recorded as `Unknown` pending reconcile or
/// prefixed with `"cancel:"`), non-`Accepted` state, `Closed` order, or mismatched `vendor_id`
/// (exact verbatim string match preserving leading zeros!).
pub(crate) async fn verify_original_order_in_ledger<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    request: &NhCancelOrderRequest,
    validated: &ValidatedNhCancel,
) -> Result<(), NhOrderError> {
    let orig = match ledger.load_record(&request.original_intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return Err(NhOrderError::pre_send_rejected(
                "nh_cancel_original_intent_not_found",
            ));
        }
        Err(err) => return Err(NhOrderError::ledger_unavailable(err.reason)),
    };
    verify_original_record_identity(&orig, scope, validated)?;
    let accepted_qty = verify_original_accepted_state(&orig, scope, validated)?;
    if let Some(snap) = &orig.reconciled {
        if snap.status == ReconcileStatus::Closed {
            return Err(NhOrderError::pre_send_rejected(
                "nh_cancel_order_already_closed",
            ));
        }
        if snap.vendor_id != validated.exact_order_id {
            return Err(NhOrderError::pre_send_rejected(
                "nh_cancel_reconciled_vendor_id_mismatch",
            ));
        }
    }
    let max_cancellable = match &orig.reconciled {
        Some(snap) => parse_positive_whole_qty(&snap.open_remaining, "nh_cancel_no_remaining")
            .map_err(NhOrderError::pre_send_rejected)?,
        None => parse_positive_whole_qty(accepted_qty, "nh_cancel_invalid_ledger_qty")
            .map_err(NhOrderError::pre_send_rejected)?,
    };
    if validated.qty_u64 > max_cancellable {
        return Err(NhOrderError::pre_send_rejected(
            "nh_cancel_qty_exceeds_remaining",
        ));
    }
    Ok(())
}

fn verify_original_record_identity(
    orig: &LedgerRecord,
    scope: &Scope,
    validated: &ValidatedNhCancel,
) -> Result<(), NhOrderError> {
    if orig.intent_key.account_id != scope.account_ref {
        return Err(NhOrderError::pre_send_rejected(
            "nh_cancel_account_mismatch",
        ));
    }
    let Some(orig_sym) = normalize_input_symbol(scope.market, &orig.intent_key.instrument_id)
    else {
        return Err(NhOrderError::pre_send_rejected(
            "nh_cancel_invalid_ledger_symbol",
        ));
    };
    if orig_sym != validated.norm_symbol {
        return Err(NhOrderError::pre_send_rejected("nh_cancel_symbol_mismatch"));
    }
    Ok(())
}

fn verify_original_accepted_state<'a>(
    orig: &'a LedgerRecord,
    scope: &Scope,
    validated: &ValidatedNhCancel,
) -> Result<&'a Qty, NhOrderError> {
    if is_nh_cancel_record(orig) {
        return Err(NhOrderError::pre_send_rejected(
            "nh_cancel_target_is_cancel_record",
        ));
    }
    let (accepted_vendor_id, accepted_qty) = match &orig.state {
        LedgerState::Accepted {
            vendor_id,
            accepted_qty,
            ..
        } => (vendor_id.as_str(), accepted_qty),
        LedgerState::Sending
        | LedgerState::NotSent { .. }
        | LedgerState::Rejected { .. }
        | LedgerState::Unknown { .. } => {
            return Err(NhOrderError::pre_send_rejected(
                "nh_cancel_original_order_not_accepted",
            ));
        }
    };
    if parse_prefixed_order_id(scope.market, accepted_vendor_id).is_none() {
        return Err(NhOrderError::pre_send_rejected(
            "nh_cancel_invalid_original_vendor_id",
        ));
    }
    if accepted_vendor_id != validated.exact_order_id {
        return Err(NhOrderError::pre_send_rejected(
            "nh_cancel_order_id_mismatch",
        ));
    }
    Ok(accepted_qty)
}

pub(crate) fn build_nh_claim(
    guard: &NhWriteGuard<'_>,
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

pub(crate) fn claim_slot(
    claim: &ClaimRequest,
    decision: Result<ClaimDecision, LedgerError>,
) -> Result<NhClaimSlot, NhOrderError> {
    match decision {
        Ok(ClaimDecision::Claimed { attempt_id }) => Ok(NhClaimSlot::Acquired(attempt_id)),
        Ok(ClaimDecision::AlreadyClaimed(record)) => Ok(NhClaimSlot::Existing(record)),
        Ok(ClaimDecision::Conflict {
            existing_fingerprint,
        }) => Err(NhOrderError::Conflict(Box::new(PayloadConflict {
            intent_key: claim.intent_key.clone(),
            existing_fingerprint,
            requested_fingerprint: claim.fingerprint.clone(),
        }))),
        Ok(ClaimDecision::GenerationMismatch { expected, actual }) => {
            Err(NhOrderError::policy_rejected(format!(
                "ledger_generation_mismatch_expected_{expected}_actual_{actual}"
            )))
        }
        Err(err) => Err(NhOrderError::ledger_unavailable(err.reason)),
    }
}

/// Persists order dispatch outcome using the SINGLE `observed_at` timestamp captured during ACK
/// parsing (Core Invariant 4: deliberately takes NO `Clock` parameter).
pub(crate) async fn record_order_outcome<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    intent_key: &IntentKey,
    attempt_id: u64,
    client_order_id: String,
    outcome: NhOrderDispatchOutcome,
    observed_at: UtcInstant,
) -> NhOrderSubmitOutcome {
    let attempt = match &outcome {
        NhOrderDispatchOutcome::Accepted(receipt) => AttemptOutcome::Accepted {
            vendor_id: receipt.order_id.clone(),
            accepted_qty: receipt.quantity.clone(),
            observed_at: receipt.observed_at,
        },
        NhOrderDispatchOutcome::Rejected { code } => AttemptOutcome::Rejected {
            reason: format!("nh_rsp_cd_{code}"),
            observed_at,
        },
        NhOrderDispatchOutcome::NotSent { reason } => AttemptOutcome::NotSent {
            reason: reason.clone(),
            observed_at,
        },
        NhOrderDispatchOutcome::Unknown { reason } => AttemptOutcome::Unknown {
            reason: reason.clone(),
            observed_at,
        },
    };
    match ledger
        .record_outcome(intent_key, attempt_id, &attempt)
        .await
    {
        Ok(record) => NhOrderSubmitOutcome::Dispatched {
            attempt_id,
            client_order_id,
            outcome,
            record: Some(Box::new(record)),
        },
        Err(err) => NhOrderSubmitOutcome::Dispatched {
            attempt_id,
            client_order_id,
            outcome: NhOrderDispatchOutcome::Unknown {
                reason: format!("nh_ledger_record_outcome_failed:{}", err.reason),
            },
            record: None,
        },
    }
}
