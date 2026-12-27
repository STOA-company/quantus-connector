//! Durable transitions after the single NH cancel dispatch.
use qb_types::time::UtcInstant;

use super::{
    order::{NhCancelDispatchOutcome, NhCancelSubmitOutcome},
    order_ledger::NH_CANCEL_VENDOR_ID_PREFIX,
};
use crate::{AttemptOutcome, CancelLedgerPort, IntentKey, LedgerError, MarkCancelSentRequest};

pub(super) async fn record_cancel_outcome<L: CancelLedgerPort + ?Sized>(
    ledger: &L,
    intent_key: &IntentKey,
    attempt_id: u64,
    client_order_id: String,
    mut outcome: NhCancelDispatchOutcome,
    observed_at: UtcInstant,
) -> NhCancelSubmitOutcome {
    let result = match &outcome {
        NhCancelDispatchOutcome::CancelPendingReconcile {
            cancel_order_id,
            quantity,
            observed_at,
            ..
        } => {
            let sent = MarkCancelSentRequest {
                attempt_id,
                vendor_id: format!("{NH_CANCEL_VENDOR_ID_PREFIX}{cancel_order_id}"),
                accepted_qty: quantity.clone(),
                observed_at: *observed_at,
            };
            match ledger.mark_cancel_sent(intent_key, &sent).await {
                Ok(_) => ledger.load_record(intent_key).await.and_then(|record| {
                    record.ok_or_else(|| LedgerError::new("nh_cancel_record_missing_after_mark"))
                }),
                Err(err) => Err(err),
            }
        }
        NhCancelDispatchOutcome::Rejected { code } => {
            let attempt = AttemptOutcome::Rejected {
                reason: format!("nh_rsp_cd_{code}"),
                observed_at,
            };
            ledger
                .record_outcome(intent_key, attempt_id, &attempt)
                .await
        }
        NhCancelDispatchOutcome::NotSent { reason } => {
            let attempt = AttemptOutcome::NotSent {
                reason: reason.clone(),
                observed_at,
            };
            ledger
                .record_outcome(intent_key, attempt_id, &attempt)
                .await
        }
        NhCancelDispatchOutcome::Unknown { reason } => {
            let attempt = AttemptOutcome::Unknown {
                reason: reason.clone(),
                observed_at,
            };
            ledger
                .record_outcome(intent_key, attempt_id, &attempt)
                .await
        }
    };
    let record = match result {
        Ok(record) => Some(Box::new(record)),
        Err(err) => {
            outcome = NhCancelDispatchOutcome::Unknown {
                reason: format!("nh_ledger_record_outcome_failed:{}", err.reason),
            };
            None
        }
    };
    NhCancelSubmitOutcome::Dispatched {
        attempt_id,
        client_order_id,
        outcome,
        record,
    }
}
