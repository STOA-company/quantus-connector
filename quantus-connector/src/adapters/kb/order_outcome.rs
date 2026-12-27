//! KB order/cancel outcome persistence with 1-shot `Unknown` fallback and process-local account freeze.
use std::{collections::BTreeSet, sync::Mutex};

use qb_types::time::{Clock, UtcInstant};

use crate::{
    adapters::kb::{
        errors::{KbOrderError, KB_ACCOUNT_FROZEN_AFTER_OUTCOME_PERSIST_FAILURE},
        order::{
            KbCancelDispatchOutcome, KbCancelSubmitOutcome, KbOrderDispatchOutcome,
            KbOrderSubmitOutcome,
        },
        order_ledger::{KbRecordCtx, KB_CANCEL_VENDOR_ID_PREFIX},
    },
    order::{AttemptOutcome, LedgerRecord, OrderLedgerPort},
    CancelLedgerPort, MarkCancelSentRequest,
};

/// Fallback `Unknown` reason persisted if primary `record_outcome` fails after wire dispatch.
pub(crate) const KB_RECORD_OUTCOME_PERSIST_FAILED: &str = "kb_record_outcome_persist_failed";

pub(crate) type FrozenAccounts = Mutex<BTreeSet<String>>;

enum PersistOutcome {
    Saved(Box<LedgerRecord>),
    FallbackUnknown {
        primary_err: String,
        record: Box<LedgerRecord>,
    },
    FrozenLocally {
        primary_err: String,
    },
}

/// Rejects any new write on `account_ref` with 0 claims and 0 HTTP if a prior post-dispatch
/// `record_outcome` and its `Unknown` fallback both failed for that account.
pub(crate) fn check_account_not_locally_frozen(
    frozen_accounts: &FrozenAccounts,
    account_ref: &str,
) -> Result<(), KbOrderError> {
    match frozen_accounts.lock() {
        Ok(guard) if !guard.contains(account_ref) => Ok(()),
        Ok(_) | Err(_) => Err(KbOrderError::ledger_unavailable(
            KB_ACCOUNT_FROZEN_AFTER_OUTCOME_PERSIST_FAILURE,
        )),
    }
}

fn mark_account_locally_frozen(frozen_accounts: &FrozenAccounts, account_ref: &str) {
    if let Ok(mut guard) = frozen_accounts.lock() {
        guard.insert(account_ref.to_owned());
    }
}

pub(crate) async fn record_kb_order_outcome<L, C>(
    ledger: &L,
    frozen_accounts: &FrozenAccounts,
    ctx: KbRecordCtx<'_>,
    outcome: KbOrderDispatchOutcome,
    clock: &C,
) -> KbOrderSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let observed_at = clock.now().unwrap_or(ctx.claimed_at);
    let attempt = match &outcome {
        KbOrderDispatchOutcome::Accepted(receipt) => AttemptOutcome::Accepted {
            vendor_id: receipt.order_id.clone(),
            accepted_qty: receipt.quantity.clone(),
            observed_at: receipt.observed_at,
        },
        KbOrderDispatchOutcome::Rejected { reason, .. } => AttemptOutcome::Rejected {
            reason: reason.clone(),
            observed_at,
        },
        KbOrderDispatchOutcome::NotSent { reason } => AttemptOutcome::NotSent {
            reason: reason.clone(),
            observed_at,
        },
        KbOrderDispatchOutcome::Unknown { reason } => AttemptOutcome::Unknown {
            reason: reason.clone(),
            observed_at,
        },
    };
    match persist_outcome_or_freeze(ledger, frozen_accounts, &ctx, &attempt, observed_at).await {
        PersistOutcome::Saved(record) => KbOrderSubmitOutcome::Dispatched {
            attempt_id: ctx.attempt_id,
            client_order_id: ctx.client_order_id,
            outcome,
            record: Some(record),
        },
        PersistOutcome::FallbackUnknown {
            primary_err,
            record,
        } => KbOrderSubmitOutcome::Dispatched {
            attempt_id: ctx.attempt_id,
            client_order_id: ctx.client_order_id,
            outcome: KbOrderDispatchOutcome::Unknown {
                reason: format!("kb_ledger_record_outcome_failed:{primary_err}"),
            },
            record: Some(record),
        },
        PersistOutcome::FrozenLocally { primary_err } => KbOrderSubmitOutcome::Dispatched {
            attempt_id: ctx.attempt_id,
            client_order_id: ctx.client_order_id,
            outcome: KbOrderDispatchOutcome::Unknown {
                reason: format!("kb_ledger_record_outcome_failed:{primary_err}"),
            },
            record: None,
        },
    }
}

pub(crate) async fn record_kb_cancel_outcome<L, C>(
    ledger: &L,
    frozen_accounts: &FrozenAccounts,
    ctx: KbRecordCtx<'_>,
    outcome: KbCancelDispatchOutcome,
    clock: &C,
) -> KbCancelSubmitOutcome
where
    L: CancelLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let observed_at = clock.now().unwrap_or(ctx.claimed_at);
    let persisted = match &outcome {
        KbCancelDispatchOutcome::CancelPendingReconcile {
            cancel_order_id,
            quantity,
            observed_at,
            ..
        } => {
            let input = MarkCancelSentRequest {
                attempt_id: ctx.attempt_id,
                vendor_id: format!("{KB_CANCEL_VENDOR_ID_PREFIX}{cancel_order_id}"),
                accepted_qty: quantity.clone(),
                observed_at: *observed_at,
            };
            match ledger.mark_cancel_sent(ctx.intent_key, &input).await {
                Ok(_) => {
                    let record = ledger.load_record(ctx.intent_key).await.ok().flatten();
                    return KbCancelSubmitOutcome::Dispatched {
                        attempt_id: ctx.attempt_id,
                        client_order_id: ctx.client_order_id,
                        outcome,
                        record: record.map(Box::new),
                    };
                }
                Err(err) => {
                    persist_unknown_or_freeze(
                        ledger,
                        frozen_accounts,
                        &ctx,
                        *observed_at,
                        err.reason,
                    )
                    .await
                }
            }
        }
        KbCancelDispatchOutcome::NotSent { reason } => {
            let attempt = AttemptOutcome::NotSent {
                reason: reason.clone(),
                observed_at,
            };
            persist_outcome_or_freeze(ledger, frozen_accounts, &ctx, &attempt, observed_at).await
        }
        KbCancelDispatchOutcome::Unknown { reason } => {
            let attempt = AttemptOutcome::Unknown {
                reason: reason.clone(),
                observed_at,
            };
            persist_outcome_or_freeze(ledger, frozen_accounts, &ctx, &attempt, observed_at).await
        }
    };
    match persisted {
        PersistOutcome::Saved(record) => KbCancelSubmitOutcome::Dispatched {
            attempt_id: ctx.attempt_id,
            client_order_id: ctx.client_order_id,
            outcome,
            record: Some(record),
        },
        PersistOutcome::FallbackUnknown {
            primary_err,
            record,
        } => KbCancelSubmitOutcome::Dispatched {
            attempt_id: ctx.attempt_id,
            client_order_id: ctx.client_order_id,
            outcome: KbCancelDispatchOutcome::Unknown {
                reason: format!("kb_ledger_record_outcome_failed:{primary_err}"),
            },
            record: Some(record),
        },
        PersistOutcome::FrozenLocally { primary_err } => KbCancelSubmitOutcome::Dispatched {
            attempt_id: ctx.attempt_id,
            client_order_id: ctx.client_order_id,
            outcome: KbCancelDispatchOutcome::Unknown {
                reason: format!("kb_ledger_record_outcome_failed:{primary_err}"),
            },
            record: None,
        },
    }
}

async fn persist_outcome_or_freeze<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    frozen_accounts: &FrozenAccounts,
    ctx: &KbRecordCtx<'_>,
    attempt: &AttemptOutcome,
    observed_at: UtcInstant,
) -> PersistOutcome {
    match ledger
        .record_outcome(ctx.intent_key, ctx.attempt_id, attempt)
        .await
    {
        Ok(record) => PersistOutcome::Saved(Box::new(record)),
        Err(err) => {
            persist_unknown_or_freeze(ledger, frozen_accounts, ctx, observed_at, err.reason).await
        }
    }
}

async fn persist_unknown_or_freeze<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    frozen_accounts: &FrozenAccounts,
    ctx: &KbRecordCtx<'_>,
    observed_at: UtcInstant,
    primary_err: String,
) -> PersistOutcome {
    let fallback = AttemptOutcome::Unknown {
        reason: KB_RECORD_OUTCOME_PERSIST_FAILED.to_owned(),
        observed_at,
    };
    match ledger
        .record_outcome(ctx.intent_key, ctx.attempt_id, &fallback)
        .await
    {
        Ok(record) => PersistOutcome::FallbackUnknown {
            primary_err,
            record: Box::new(record),
        },
        Err(_) => {
            mark_account_locally_frozen(frozen_accounts, &ctx.intent_key.account_id);
            PersistOutcome::FrozenLocally { primary_err }
        }
    }
}
