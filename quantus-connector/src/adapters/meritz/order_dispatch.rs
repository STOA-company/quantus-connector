//! Single-POST Meritz wire dispatch, body-first response decoding, and ledger outcome recording.
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Price, Qty,
};
use serde_json::Value;

use crate::{
    adapters::meritz::{
        http::MeritzTransport,
        json::parse_json_reject_duplicate_keys,
        order::{
            MeritzCancelDispatchOutcome, MeritzCancelReceipt, MeritzCancelSubmitOutcome,
            MeritzOrderDispatchOutcome, MeritzOrderReceipt, MeritzOrderSubmitOutcome,
        },
        order_gate::{verify_grant_before_send, MeritzDispatchGrant},
        order_ledger::{
            persist_unknown_fallback_or_freeze, LocalFrozenAccounts, MERITZ_CANCEL_VENDOR_ID_PREFIX,
        },
        order_wire::PreparedMeritzWrite,
        parse::parse_meritz_order_no_val,
        write_errors::{classify_meritz_write, MeritzWriteVerdict},
    },
    core::Scope,
    order::{AttemptOutcome, IntentKey, OrderLedgerPort, OrderSide},
    CancelLedgerPort, MarkCancelSentRequest,
};

pub(crate) struct OrderPostMeta<'a> {
    pub(crate) scope: &'a Scope,
    pub(crate) original_order_id: Option<&'a str>,
    pub(crate) symbol: &'a str,
    pub(crate) side: OrderSide,
    pub(crate) quantity: &'a Qty,
    pub(crate) price: &'a Price,
    pub(crate) send_now: UtcInstant,
}

pub(crate) struct CancelPostMeta<'a> {
    pub(crate) scope: &'a Scope,
    pub(crate) original_order_id: &'a str,
    pub(crate) symbol: &'a str,
    pub(crate) quantity: &'a Qty,
    pub(crate) send_now: UtcInstant,
}

/// Dispatches at most one `NoRetry` POST for new-order or modify-order and decodes body-first.
pub(crate) async fn dispatch_order_wire<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    grant: MeritzDispatchGrant,
    prepared: PreparedMeritzWrite,
    meta: OrderPostMeta<'_>,
    clock: &C,
    deadline: Deadline,
) -> MeritzOrderDispatchOutcome {
    if let Err(err) = verify_grant_before_send(&grant, meta.scope) {
        return MeritzOrderDispatchOutcome::Unknown {
            reason: err.to_string(),
        };
    }
    let resp = match transport
        .post_write_raw(prepared.path, prepared.body, meta.send_now, deadline)
        .await
    {
        Ok(resp) => resp,
        Err(reason) => return MeritzOrderDispatchOutcome::Unknown { reason },
    };
    let obj = match parse_json_reject_duplicate_keys(&resp.body) {
        Ok(map) => map,
        Err(reason) => return MeritzOrderDispatchOutcome::Unknown { reason },
    };
    match classify_meritz_write(resp.status, &obj) {
        MeritzWriteVerdict::Rejected { kind, code } => {
            return MeritzOrderDispatchOutcome::Rejected { kind, code };
        }
        MeritzWriteVerdict::Unknown { reason } => {
            return MeritzOrderDispatchOutcome::Unknown { reason };
        }
        MeritzWriteVerdict::Accepted => {}
    }
    let Some((_, order_id)) = obj
        .get("data")
        .and_then(Value::as_object)
        .and_then(|d| parse_meritz_order_no_val(d.get("oder_no")))
    else {
        return MeritzOrderDispatchOutcome::Unknown {
            reason: "meritz_write_invalid_oder_no".to_owned(),
        };
    };
    let Ok(observed_at) = clock.now() else {
        return MeritzOrderDispatchOutcome::Unknown {
            reason: "post_dispatch_clock_failure".to_owned(),
        };
    };
    MeritzOrderDispatchOutcome::Accepted(MeritzOrderReceipt {
        order_id,
        original_order_id: meta.original_order_id.map(str::to_owned),
        symbol: meta.symbol.to_owned(),
        market: meta.scope.market,
        side: meta.side,
        quantity: meta.quantity.clone(),
        price: meta.price.clone(),
        observed_at,
    })
}

/// Dispatches at most one `NoRetry` POST for cancel-order and decodes body-first.
pub(crate) async fn dispatch_cancel_wire<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    grant: MeritzDispatchGrant,
    prepared: PreparedMeritzWrite,
    meta: CancelPostMeta<'_>,
    clock: &C,
    deadline: Deadline,
) -> MeritzCancelDispatchOutcome {
    if let Err(err) = verify_grant_before_send(&grant, meta.scope) {
        return MeritzCancelDispatchOutcome::Unknown {
            reason: err.to_string(),
        };
    }
    let resp = match transport
        .post_write_raw(prepared.path, prepared.body, meta.send_now, deadline)
        .await
    {
        Ok(resp) => resp,
        Err(reason) => return MeritzCancelDispatchOutcome::Unknown { reason },
    };
    let obj = match parse_json_reject_duplicate_keys(&resp.body) {
        Ok(map) => map,
        Err(reason) => return MeritzCancelDispatchOutcome::Unknown { reason },
    };
    match classify_meritz_write(resp.status, &obj) {
        MeritzWriteVerdict::Rejected { kind, code } => {
            return MeritzCancelDispatchOutcome::Rejected { kind, code };
        }
        MeritzWriteVerdict::Unknown { reason } => {
            return MeritzCancelDispatchOutcome::Unknown { reason };
        }
        MeritzWriteVerdict::Accepted => {}
    }
    let Some((_, cancel_order_id)) = obj
        .get("data")
        .and_then(Value::as_object)
        .and_then(|d| parse_meritz_order_no_val(d.get("oder_no")))
    else {
        return MeritzCancelDispatchOutcome::Unknown {
            reason: "meritz_cancel_invalid_oder_no".to_owned(),
        };
    };
    if cancel_order_id == meta.original_order_id {
        return MeritzCancelDispatchOutcome::Unknown {
            reason: "meritz_cancel_id_matches_parent".to_owned(),
        };
    }
    let Ok(observed_at) = clock.now() else {
        return MeritzCancelDispatchOutcome::Unknown {
            reason: "post_dispatch_clock_failure".to_owned(),
        };
    };
    MeritzCancelDispatchOutcome::Accepted(MeritzCancelReceipt {
        cancel_order_id,
        original_order_id: meta.original_order_id.to_owned(),
        symbol: meta.symbol.to_owned(),
        market: meta.scope.market,
        quantity: meta.quantity.clone(),
        observed_at,
    })
}

pub(crate) struct OutcomeRecordCtx<'a> {
    pub(crate) intent_key: &'a IntentKey,
    pub(crate) attempt_id: u64,
    pub(crate) client_order_id: String,
    pub(crate) claimed_at: UtcInstant,
    pub(crate) locally_frozen_accounts: &'a LocalFrozenAccounts,
}

pub(crate) async fn record_order_outcome<L, C>(
    ledger: &L,
    ctx: OutcomeRecordCtx<'_>,
    outcome: MeritzOrderDispatchOutcome,
    clock: &C,
) -> MeritzOrderSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let observed_at = clock.now().unwrap_or(ctx.claimed_at);
    let attempt = match &outcome {
        MeritzOrderDispatchOutcome::Accepted(receipt) => AttemptOutcome::Accepted {
            vendor_id: receipt.order_id.clone(),
            accepted_qty: receipt.quantity.clone(),
            observed_at: receipt.observed_at,
        },
        MeritzOrderDispatchOutcome::Rejected { kind, code } => AttemptOutcome::Rejected {
            reason: format!("{}:{code}", kind.as_reason_prefix()),
            observed_at,
        },
        MeritzOrderDispatchOutcome::Unknown { reason } => AttemptOutcome::Unknown {
            reason: reason.clone(),
            observed_at,
        },
    };
    match ledger
        .record_outcome(ctx.intent_key, ctx.attempt_id, &attempt)
        .await
    {
        Ok(record) => MeritzOrderSubmitOutcome::Dispatched {
            attempt_id: ctx.attempt_id,
            client_order_id: ctx.client_order_id,
            outcome,
            record: Some(Box::new(record)),
        },
        Err(err) => {
            let record = persist_unknown_fallback_or_freeze(
                ledger,
                ctx.intent_key,
                ctx.attempt_id,
                observed_at,
                clock,
                ctx.locally_frozen_accounts,
            )
            .await;
            MeritzOrderSubmitOutcome::Dispatched {
                attempt_id: ctx.attempt_id,
                client_order_id: ctx.client_order_id,
                outcome: MeritzOrderDispatchOutcome::Unknown {
                    reason: format!("meritz_ledger_record_failed:{}", err.reason),
                },
                record,
            }
        }
    }
}

pub(crate) async fn record_cancel_outcome<L, C>(
    ledger: &L,
    ctx: OutcomeRecordCtx<'_>,
    outcome: MeritzCancelDispatchOutcome,
    clock: &C,
) -> MeritzCancelSubmitOutcome
where
    L: CancelLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let observed_at = clock.now().unwrap_or(ctx.claimed_at);
    let result = match &outcome {
        MeritzCancelDispatchOutcome::Accepted(receipt) => {
            let sent = MarkCancelSentRequest {
                attempt_id: ctx.attempt_id,
                vendor_id: format!(
                    "{MERITZ_CANCEL_VENDOR_ID_PREFIX}{}",
                    receipt.cancel_order_id
                ),
                accepted_qty: receipt.quantity.clone(),
                observed_at: receipt.observed_at,
            };
            match ledger.mark_cancel_sent(ctx.intent_key, &sent).await {
                Ok(_) => Ok(ledger.load_record(ctx.intent_key).await.ok().flatten()),
                Err(err) => Err(err),
            }
        }
        MeritzCancelDispatchOutcome::Rejected { kind, code } => {
            let attempt = AttemptOutcome::Rejected {
                reason: format!("{}:{code}", kind.as_reason_prefix()),
                observed_at,
            };
            ledger
                .record_outcome(ctx.intent_key, ctx.attempt_id, &attempt)
                .await
                .map(Some)
        }
        MeritzCancelDispatchOutcome::Unknown { reason } => {
            let attempt = AttemptOutcome::Unknown {
                reason: reason.clone(),
                observed_at,
            };
            ledger
                .record_outcome(ctx.intent_key, ctx.attempt_id, &attempt)
                .await
                .map(Some)
        }
    };
    match result {
        Ok(record) => MeritzCancelSubmitOutcome::Dispatched {
            attempt_id: ctx.attempt_id,
            client_order_id: ctx.client_order_id,
            outcome,
            record: record.map(Box::new),
        },
        Err(err) => {
            let record = persist_unknown_fallback_or_freeze(
                ledger,
                ctx.intent_key,
                ctx.attempt_id,
                observed_at,
                clock,
                ctx.locally_frozen_accounts,
            )
            .await;
            MeritzCancelSubmitOutcome::Dispatched {
                attempt_id: ctx.attempt_id,
                client_order_id: ctx.client_order_id,
                outcome: MeritzCancelDispatchOutcome::Unknown {
                    reason: format!("meritz_ledger_record_failed:{}", err.reason),
                },
                record,
            }
        }
    }
}
