//! Durable finalization of LS cancel attempts.
use qb_types::{
    time::{Clock, UtcInstant},
    Currency,
};

use crate::{
    adapters::ls::{
        errors::LsOrderError,
        order::{LsCancelDispatchOutcome, LsCancelOrderRequest, LsCancelSubmitOutcome},
        order_gate::LsWriteGuard,
        order_ledger::{check_existing_ls_intent, ls_claim_request, resolve_ls_claim, LsClaimSlot},
    },
    AttemptOutcome, CancelAttributionMode, CancelClaimRequest, CancelLedgerPort, IntentKey,
    LedgerError, LedgerRecord, MarkCancelSentRequest, PayloadFingerprint,
};

pub(crate) async fn record_cancel_outcome<L, C>(
    ledger: &L,
    intent_key: &IntentKey,
    attempt_id: u64,
    client_order_id: String,
    outcome: LsCancelDispatchOutcome,
    claimed_at: UtcInstant,
    clock: &C,
) -> LsCancelSubmitOutcome
where
    L: CancelLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let observed_at = clock.now().unwrap_or(claimed_at);
    let record = match &outcome {
        LsCancelDispatchOutcome::CancelPendingReconcile {
            cancel_order_id,
            quantity,
            observed_at,
            ..
        } => {
            persist_cancel_ack(
                ledger,
                intent_key,
                &MarkCancelSentRequest {
                    attempt_id,
                    vendor_id: cancel_order_id.clone(),
                    accepted_qty: quantity.clone(),
                    observed_at: *observed_at,
                },
            )
            .await
        }
        LsCancelDispatchOutcome::NotSent { reason } => {
            let attempt = AttemptOutcome::NotSent {
                reason: reason.clone(),
                observed_at,
            };
            ledger
                .record_outcome(intent_key, attempt_id, &attempt)
                .await
        }
        LsCancelDispatchOutcome::Unknown { reason } => {
            let attempt = AttemptOutcome::Unknown {
                reason: reason.clone(),
                observed_at,
            };
            ledger
                .record_outcome(intent_key, attempt_id, &attempt)
                .await
        }
    };
    match record {
        Ok(record) => LsCancelSubmitOutcome::Dispatched {
            attempt_id,
            client_order_id,
            outcome,
            record: Some(Box::new(record)),
        },
        Err(err) => LsCancelSubmitOutcome::Dispatched {
            attempt_id,
            client_order_id,
            outcome: LsCancelDispatchOutcome::Unknown {
                reason: format!("ls_ledger_record_outcome_failed:{}", err.reason),
            },
            record: None,
        },
    }
}

async fn persist_cancel_ack<L: CancelLedgerPort + ?Sized>(
    ledger: &L,
    key: &IntentKey,
    receipt: &MarkCancelSentRequest,
) -> Result<LedgerRecord, LedgerError> {
    ledger.mark_cancel_sent(key, receipt).await?;
    ledger
        .load_record(key)
        .await?
        .ok_or_else(|| LedgerError::new("ls_missing_marked_cancel_record"))
}

pub(super) async fn check_existing_ls_cancel<L: CancelLedgerPort + ?Sized>(
    ledger: &L,
    key: &IntentKey,
    parent_key: &IntentKey,
    fingerprint: &PayloadFingerprint,
) -> Result<Option<Box<LedgerRecord>>, LsOrderError> {
    let Some(record) = check_existing_ls_intent(ledger, key, fingerprint).await? else {
        return Ok(None);
    };
    let link = ledger
        .load_cancel_link(key)
        .await
        .map_err(|err| LsOrderError::ledger_unavailable(err.reason))?;
    if link.is_none_or(|link| {
        &link.parent_key != parent_key || link.attribution_mode != CancelAttributionMode::PerCancel
    }) {
        return Err(LsOrderError::pre_send_rejected("ls_invalid_cancel_link"));
    }
    Ok(Some(record))
}

pub(super) async fn claim_ls_cancel<L: CancelLedgerPort + ?Sized>(
    ledger: &L,
    guard: &LsWriteGuard<'_>,
    request: &LsCancelOrderRequest,
    fingerprint: &PayloadFingerprint,
    client_order_id: &str,
    currency: &Currency,
    claimed_at: UtcInstant,
) -> Result<LsClaimSlot, LsOrderError> {
    let request = CancelClaimRequest {
        claim: ls_claim_request(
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
    resolve_ls_claim(&request.claim, ledger.claim_cancel_sending(&request).await)
}
