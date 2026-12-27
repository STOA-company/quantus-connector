//! Atomic ledger claim, cancel pre-binding check, and outcome persistence via `OrderLedgerPort`.
use qb_types::{
    time::{Clock, UtcInstant},
    Currency, Qty,
};

use crate::{
    adapters::krw_common::{
        errors::KrwWireError,
        order::{
            KrwCancelOrderRequest, KrwCancelOutcome, KrwCancelSubmitOutcome,
            KrwOrderDispatchOutcome, KrwOrderError, KrwOrderSubmitOutcome,
        },
        order_gate::KrwWriteGuard,
        KrwScope,
    },
    order::{
        AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerRecord, LedgerState,
        OrderLedgerPort, PayloadFingerprint,
    },
    order_gate::PayloadConflict,
    reconcile::ReconcileStatus,
};

pub(crate) enum KrwClaimSlot {
    Acquired(u64),
    Existing(Box<LedgerRecord>),
}

pub(crate) async fn claim_krw_intent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    guard: &KrwWriteGuard<'_>,
    fingerprint: PayloadFingerprint,
    client_order_id: String,
    requested_qty: Qty,
    order_currency: Currency,
    claimed_at: UtcInstant,
) -> Result<KrwClaimSlot, KrwOrderError> {
    let claim = ClaimRequest {
        intent_key: guard.intent_key.clone(),
        fingerprint: fingerprint.clone(),
        client_order_id,
        requested_qty,
        order_currency,
        generation: guard.policy.generation,
        claimed_at,
    };
    interpret_claim(guard, fingerprint, ledger.claim_sending(&claim).await)
}

pub(crate) fn interpret_claim(
    guard: &KrwWriteGuard<'_>,
    fingerprint: PayloadFingerprint,
    decision: Result<ClaimDecision, crate::LedgerError>,
) -> Result<KrwClaimSlot, KrwOrderError> {
    match decision {
        Ok(ClaimDecision::Claimed { attempt_id }) => Ok(KrwClaimSlot::Acquired(attempt_id)),
        Ok(ClaimDecision::AlreadyClaimed(existing)) => Ok(KrwClaimSlot::Existing(existing)),
        Ok(ClaimDecision::Conflict {
            existing_fingerprint,
        }) => Err(KrwOrderError::Conflict(Box::new(PayloadConflict {
            intent_key: guard.intent_key.clone(),
            existing_fingerprint,
            requested_fingerprint: fingerprint,
        }))),
        Ok(ClaimDecision::GenerationMismatch { expected, actual }) => {
            Err(KrwOrderError::approval_rejected(format!(
                "ledger_generation_mismatch_expected_{expected}_actual_{actual}"
            )))
        }
        Err(err) => Err(KrwOrderError::LedgerUnavailable { reason: err.reason }),
    }
}

pub(crate) async fn verify_original_krw_order_in_ledger<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &KrwScope,
    request: &KrwCancelOrderRequest,
    canonical_symbol: &str,
) -> Result<LedgerRecord, KrwOrderError> {
    let venue = scope.venue.as_wire_str();
    let orig = match ledger.load_record(&request.original_intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return Err(KrwOrderError::pre_send_rejected(format!(
                "{venue}_cancel_original_order_not_in_ledger"
            )));
        }
        Err(err) => return Err(KrwOrderError::LedgerUnavailable { reason: err.reason }),
    };
    if orig.intent_key.account_id != scope.account_ref {
        return Err(KrwOrderError::pre_send_rejected(format!(
            "{venue}_cancel_account_mismatch"
        )));
    }
    if orig.intent_key.instrument_id != canonical_symbol {
        return Err(KrwOrderError::pre_send_rejected(format!(
            "{venue}_cancel_symbol_mismatch"
        )));
    }
    if orig
        .reconciled
        .as_ref()
        .is_some_and(|snap| snap.status == ReconcileStatus::Closed)
    {
        return Err(KrwOrderError::pre_send_rejected(format!(
            "{venue}_cancel_order_already_closed"
        )));
    }
    let known_vendor_id = orig
        .reconciled
        .as_ref()
        .map(|snap| snap.vendor_id.as_str())
        .or(match &orig.state {
            LedgerState::Accepted { vendor_id, .. } => Some(vendor_id.as_str()),
            LedgerState::Sending
            | LedgerState::NotSent { .. }
            | LedgerState::Rejected { .. }
            | LedgerState::Unknown { .. } => None,
        });
    if let Some(vid) = known_vendor_id {
        if vid != request.order_id {
            return Err(KrwOrderError::pre_send_rejected(format!(
                "{venue}_cancel_order_id_mismatch"
            )));
        }
    }
    // Every KRW venue cancels only a parent whose venue order id is confirmed.
    if known_vendor_id.is_none() {
        return Err(KrwOrderError::pre_send_rejected(format!(
            "{venue}_cancel_unconfirmed_parent"
        )));
    }
    if request
        .client_order_id
        .as_deref()
        .is_some_and(|cid| cid != orig.client_order_id)
    {
        return Err(KrwOrderError::pre_send_rejected(format!(
            "{venue}_cancel_client_order_id_mismatch"
        )));
    }
    Ok(orig)
}

/// Maps a [`KrwWireError`] during `submit_order` into `Rejected` (ONLY for definitive pre-exec
/// rejections) or `Unknown` (preserving `wire_error` including HTTP 429 body!).
pub(crate) fn wire_error_to_order_outcome(err: KrwWireError) -> KrwOrderDispatchOutcome {
    // A venue-confirmed refusal is conclusive for this attempt. Never automatically
    // retry, and keep ambiguous 429s, duplicates, transport and 5xx failures frozen.
    let explicit_refusal = err.exchange == super::KrwVenue::Upbit
        && matches!(
            (err.status, err.code.as_deref()),
            (Some(429), Some("too_many_requests"))
                | (
                    Some(400),
                    Some(
                        "under_min_total_bid"
                            | "under_min_total_ask"
                            | "invalid_price_bid"
                            | "invalid_price_ask"
                            | "validation_error"
                    )
                )
        );
    if explicit_refusal || err.kind.is_definitive_order_reject() {
        let code = err
            .code
            .clone()
            .unwrap_or_else(|| err.kind.as_code_str().to_owned());
        KrwOrderDispatchOutcome::Rejected {
            error_code: code,
            message: err.message,
            error_kind: err.kind,
        }
    } else {
        KrwOrderDispatchOutcome::Unknown {
            reason: err.reason.clone(),
            wire_error: Some(err),
        }
    }
}

/// Maps a [`KrwWireError`] during `cancel_order` into `Rejected` or `Unknown`.
pub(crate) fn wire_error_to_cancel_outcome(err: KrwWireError) -> KrwCancelOutcome {
    if err.kind.is_definitive_order_reject() {
        let code = err
            .code
            .clone()
            .unwrap_or_else(|| err.kind.as_code_str().to_owned());
        KrwCancelOutcome::Rejected {
            error_code: code,
            message: err.message,
            error_kind: err.kind,
        }
    } else {
        KrwCancelOutcome::Unknown {
            reason: err.reason.clone(),
            wire_error: Some(err),
        }
    }
}

pub(crate) struct KrwOrderFinishCtx<'a> {
    pub(crate) intent_key: &'a IntentKey,
    pub(crate) attempt_id: u64,
    pub(crate) client_order_id: String,
    pub(crate) requested_qty: &'a Qty,
    pub(crate) fallback_at: UtcInstant,
}

pub(crate) async fn finish_krw_order_dispatch<L, C>(
    ledger: &L,
    ctx: KrwOrderFinishCtx<'_>,
    outcome: KrwOrderDispatchOutcome,
    clock: &C,
) -> KrwOrderSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let observed_at = clock.now().unwrap_or(ctx.fallback_at);
    let attempt = match &outcome {
        KrwOrderDispatchOutcome::Accepted { order_id, .. } => AttemptOutcome::Accepted {
            vendor_id: order_id.clone(),
            accepted_qty: ctx.requested_qty.clone(),
            observed_at,
        },
        KrwOrderDispatchOutcome::Rejected {
            error_code,
            error_kind,
            ..
        } => AttemptOutcome::Rejected {
            reason: format!("{}:{error_code}", error_kind.as_code_str()),
            observed_at,
        },
        KrwOrderDispatchOutcome::Unknown { reason, .. } => AttemptOutcome::Unknown {
            reason: reason.clone(),
            observed_at,
        },
    };
    match ledger
        .record_outcome(ctx.intent_key, ctx.attempt_id, &attempt)
        .await
    {
        Ok(saved) => KrwOrderSubmitOutcome::Dispatched {
            attempt_id: ctx.attempt_id,
            client_order_id: ctx.client_order_id,
            outcome,
            record: Some(Box::new(saved)),
        },
        Err(err) => KrwOrderSubmitOutcome::Dispatched {
            attempt_id: ctx.attempt_id,
            client_order_id: ctx.client_order_id,
            outcome: KrwOrderDispatchOutcome::Unknown {
                reason: format!("ledger_record_outcome_failed:{}", err.reason),
                wire_error: None,
            },
            record: None,
        },
    }
}

pub(crate) async fn finish_krw_cancel_dispatch<L, C>(
    ledger: &L,
    intent_key: &IntentKey,
    attempt_id: u64,
    client_order_id: String,
    fallback_at: UtcInstant,
    outcome: KrwCancelOutcome,
    clock: &C,
) -> KrwCancelSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let observed_at = clock.now().unwrap_or(fallback_at);
    let attempt = match &outcome {
        // Cancel ACK is NEVER final cancellation proof -> persist Unknown until reconciled.
        KrwCancelOutcome::CancelPendingReconcile { order_id, .. } => AttemptOutcome::Unknown {
            reason: format!("cancel_pending_reconcile:{order_id}"),
            observed_at,
        },
        KrwCancelOutcome::Rejected {
            error_code,
            error_kind,
            ..
        } => AttemptOutcome::Rejected {
            reason: format!("{}:{error_code}", error_kind.as_code_str()),
            observed_at,
        },
        KrwCancelOutcome::Unknown { reason, .. } => AttemptOutcome::Unknown {
            reason: reason.clone(),
            observed_at,
        },
    };
    match ledger
        .record_outcome(intent_key, attempt_id, &attempt)
        .await
    {
        Ok(saved) => KrwCancelSubmitOutcome::Dispatched {
            attempt_id,
            client_order_id,
            outcome,
            record: Some(Box::new(saved)),
        },
        Err(err) => KrwCancelSubmitOutcome::Dispatched {
            attempt_id,
            client_order_id,
            outcome: KrwCancelOutcome::Unknown {
                reason: format!("ledger_record_outcome_failed:{}", err.reason),
                wire_error: None,
            },
            record: None,
        },
    }
}
