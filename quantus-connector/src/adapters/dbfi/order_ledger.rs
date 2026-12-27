//! Atomic ledger claim, cancel original-order pre-check, and outcome persistence for DBFI writes.
use qb_types::{
    time::{Clock, UtcInstant},
    Currency, Qty,
};

use crate::{
    adapters::dbfi::{
        errors::DbfiOrderError,
        order::{
            DbfiCancelDispatchOutcome, DbfiCancelOrderRequest, DbfiCancelSubmitOutcome,
            DbfiOrderDispatchOutcome, DbfiOrderSubmitOutcome,
        },
        order_gate::DbfiWriteGuard,
        order_validate::ValidatedDbfiCancel,
        read_parse::{
            normalize_input_symbol, parse_positive_order_no_str, parse_positive_whole_qty,
        },
        reconcile_snapshot::prior_record_vendor_id,
    },
    core::Scope,
    order::{
        AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerRecord, OrderLedgerPort,
        PayloadFingerprint,
    },
    order_gate::PayloadConflict,
    reconcile::ReconcileStatus,
};

pub(crate) enum DbfiClaimSlot {
    Acquired(u64),
    Existing(Box<LedgerRecord>),
}

pub(crate) async fn check_existing_dbfi_intent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    intent_key: &IntentKey,
    fingerprint: &PayloadFingerprint,
) -> Result<Option<Box<LedgerRecord>>, DbfiOrderError> {
    match ledger.load_record(intent_key).await {
        Ok(Some(existing)) => {
            if &existing.fingerprint == fingerprint {
                Ok(Some(Box::new(existing)))
            } else {
                Err(DbfiOrderError::Conflict(Box::new(PayloadConflict {
                    intent_key: intent_key.clone(),
                    existing_fingerprint: existing.fingerprint,
                    requested_fingerprint: fingerprint.clone(),
                })))
            }
        }
        Ok(None) => Ok(None),
        Err(err) => Err(DbfiOrderError::ledger_unavailable(err.reason)),
    }
}

/// Pre-checks the original order in the durable ledger before claiming or sending a cancel POST.
pub(crate) async fn verify_original_order_in_ledger<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    request: &DbfiCancelOrderRequest,
    validated: &ValidatedDbfiCancel,
) -> Result<(), DbfiOrderError> {
    let orig = match ledger.load_record(&request.original_intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return Err(DbfiOrderError::pre_send_rejected(
                "dbfi_cancel_original_intent_not_found",
            ));
        }
        Err(err) => return Err(DbfiOrderError::ledger_unavailable(err.reason)),
    };
    if orig.intent_key.account_id != scope.account_ref {
        return Err(DbfiOrderError::pre_send_rejected(
            "dbfi_cancel_account_mismatch",
        ));
    }
    let Some(orig_sym) = normalize_input_symbol(scope.market, &orig.intent_key.instrument_id)
    else {
        return Err(DbfiOrderError::pre_send_rejected(
            "dbfi_cancel_invalid_ledger_symbol",
        ));
    };
    if orig_sym != validated.norm_symbol {
        return Err(DbfiOrderError::pre_send_rejected(
            "dbfi_cancel_symbol_mismatch",
        ));
    }
    if orig
        .reconciled
        .as_ref()
        .is_some_and(|snap| snap.status == ReconcileStatus::Closed)
    {
        return Err(DbfiOrderError::pre_send_rejected(
            "dbfi_cancel_order_already_closed",
        ));
    }
    let Some(known_vendor) = prior_record_vendor_id(&orig).and_then(parse_positive_order_no_str)
    else {
        return Err(DbfiOrderError::pre_send_rejected(
            "dbfi_cancel_original_order_unconfirmed",
        ));
    };
    if known_vendor != validated.original_order_no {
        return Err(DbfiOrderError::pre_send_rejected(
            "dbfi_cancel_order_id_mismatch",
        ));
    }
    let max_cancellable = match &orig.reconciled {
        Some(snap) => parse_positive_whole_qty(&snap.open_remaining, "dbfi_cancel_no_remaining")
            .map_err(DbfiOrderError::pre_send_rejected)?,
        None => parse_positive_whole_qty(&orig.requested_qty, "dbfi_cancel_invalid_ledger_qty")
            .map_err(DbfiOrderError::pre_send_rejected)?,
    };
    if validated.qty_u64 > max_cancellable {
        return Err(DbfiOrderError::pre_send_rejected(
            "dbfi_cancel_qty_exceeds_remaining",
        ));
    }
    Ok(())
}

pub(crate) async fn claim_dbfi_intent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    guard: &DbfiWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    client_order_id: &str,
    requested_qty: &Qty,
    order_currency: &Currency,
    claimed_at: UtcInstant,
) -> Result<DbfiClaimSlot, DbfiOrderError> {
    let claim = ClaimRequest {
        intent_key: guard.intent_key.clone(),
        fingerprint: fingerprint.clone(),
        client_order_id: client_order_id.to_owned(),
        requested_qty: requested_qty.clone(),
        order_currency: order_currency.clone(),
        generation: guard.policy.generation,
        claimed_at,
    };
    match ledger.claim_sending(&claim).await {
        Ok(ClaimDecision::Claimed { attempt_id }) => Ok(DbfiClaimSlot::Acquired(attempt_id)),
        Ok(ClaimDecision::AlreadyClaimed(record)) => Ok(DbfiClaimSlot::Existing(record)),
        Ok(ClaimDecision::Conflict {
            existing_fingerprint,
        }) => Err(DbfiOrderError::Conflict(Box::new(PayloadConflict {
            intent_key: guard.intent_key.clone(),
            existing_fingerprint,
            requested_fingerprint: fingerprint.clone(),
        }))),
        Ok(ClaimDecision::GenerationMismatch { expected, actual }) => {
            Err(DbfiOrderError::policy_rejected(format!(
                "ledger_generation_mismatch_expected_{expected}_actual_{actual}"
            )))
        }
        Err(err) => Err(DbfiOrderError::ledger_unavailable(err.reason)),
    }
}

pub(crate) async fn record_order_outcome<L, C>(
    ledger: &L,
    intent_key: &IntentKey,
    attempt_id: u64,
    client_order_id: String,
    outcome: DbfiOrderDispatchOutcome,
    claimed_at: UtcInstant,
    clock: &C,
) -> DbfiOrderSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let observed_at = clock.now().unwrap_or(claimed_at);
    let attempt = match &outcome {
        DbfiOrderDispatchOutcome::Accepted(receipt) => AttemptOutcome::Accepted {
            vendor_id: receipt.order_id.clone(),
            accepted_qty: receipt.quantity.clone(),
            observed_at: receipt.observed_at,
        },
        DbfiOrderDispatchOutcome::Rejected { code } => AttemptOutcome::Rejected {
            reason: format!("dbfi_rsp_cd_{code}"),
            observed_at,
        },
        DbfiOrderDispatchOutcome::NotSent { reason } => AttemptOutcome::NotSent {
            reason: reason.clone(),
            observed_at,
        },
        DbfiOrderDispatchOutcome::Unknown { reason } => AttemptOutcome::Unknown {
            reason: reason.clone(),
            observed_at,
        },
    };
    match ledger
        .record_outcome(intent_key, attempt_id, &attempt)
        .await
    {
        Ok(record) => DbfiOrderSubmitOutcome::Dispatched {
            attempt_id,
            client_order_id,
            outcome,
            record: Some(Box::new(record)),
        },
        Err(err) => DbfiOrderSubmitOutcome::Dispatched {
            attempt_id,
            client_order_id,
            outcome: DbfiOrderDispatchOutcome::Unknown {
                reason: format!("dbfi_ledger_record_outcome_failed:{}", err.reason),
            },
            record: None,
        },
    }
}

pub(crate) async fn record_cancel_outcome<L, C>(
    ledger: &L,
    intent_key: &IntentKey,
    attempt_id: u64,
    client_order_id: String,
    outcome: DbfiCancelDispatchOutcome,
    claimed_at: UtcInstant,
    clock: &C,
) -> DbfiCancelSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let observed_at = clock.now().unwrap_or(claimed_at);
    let attempt = match &outcome {
        DbfiCancelDispatchOutcome::CancelPendingReconcile { observed_at, .. } => {
            AttemptOutcome::Unknown {
                reason: "dbfi_cancel_pending_reconcile".to_owned(),
                observed_at: *observed_at,
            }
        }
        DbfiCancelDispatchOutcome::Rejected { code } => AttemptOutcome::Rejected {
            reason: format!("dbfi_rsp_cd_{code}"),
            observed_at,
        },
        DbfiCancelDispatchOutcome::NotSent { reason } => AttemptOutcome::NotSent {
            reason: reason.clone(),
            observed_at,
        },
        DbfiCancelDispatchOutcome::Unknown { reason } => AttemptOutcome::Unknown {
            reason: reason.clone(),
            observed_at,
        },
    };
    match ledger
        .record_outcome(intent_key, attempt_id, &attempt)
        .await
    {
        Ok(record) => DbfiCancelSubmitOutcome::Dispatched {
            attempt_id,
            client_order_id,
            outcome,
            record: Some(Box::new(record)),
        },
        Err(err) => DbfiCancelSubmitOutcome::Dispatched {
            attempt_id,
            client_order_id,
            outcome: DbfiCancelDispatchOutcome::Unknown {
                reason: format!("dbfi_ledger_record_outcome_failed:{}", err.reason),
            },
            record: None,
        },
    }
}
