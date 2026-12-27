//! Post-dispatch ledger persistence helpers for Bitget order and cancel writes.
use qb_types::{
    time::{Clock, UtcInstant},
    Currency, Qty,
};

use crate::{
    adapters::bitget::{
        order::{
            BitgetCancelOutcome, BitgetCancelSubmitOutcome, BitgetOrderDispatchOutcome,
            BitgetOrderError, BitgetOrderSubmitOutcome,
        },
        order_ledger::BitgetDispatchRecordCtx,
        types::{bitget_format_plain_decimal, BitgetOrderUnit},
    },
    cancel_ledger::{CancelLedgerPort, MarkCancelSentRequest},
    order::{AttemptOutcome, LedgerError, LedgerRecord, LedgerState, OrderLedgerPort},
};

const BITGET_CANCEL_VENDOR_PREFIX: &str = "bitget-cancel:";
pub(crate) const BITGET_QUOTE_COIN_ACCEPTED_PREFIX: &str = "bitget_quote_coin_accepted:";

/// Extracts the vendor `orderId` from a persisted Bitget `QuoteCoin` ledger marker, if present.
pub(crate) fn extract_quote_coin_vendor_id(record: &LedgerRecord) -> Option<&str> {
    let LedgerState::Unknown { reason, .. } = &record.state else {
        return None;
    };
    let rest = reason.strip_prefix(BITGET_QUOTE_COIN_ACCEPTED_PREFIX)?;
    let vendor = rest.split(':').next()?;
    (!vendor.is_empty()).then_some(vendor)
}

/// Inspects a Bitget [`LedgerRecord`] to distinguish `QuoteCoin` market-buy budgets from `BaseCoin`.
pub fn bitget_ledger_record_unit(record: &LedgerRecord) -> Option<BitgetOrderUnit> {
    if extract_quote_coin_vendor_id(record).is_some() {
        return Some(BitgetOrderUnit::QuoteCoin);
    }
    match &record.state {
        LedgerState::Accepted { .. } => Some(BitgetOrderUnit::BaseCoin),
        LedgerState::Sending
        | LedgerState::NotSent { .. }
        | LedgerState::Rejected { .. }
        | LedgerState::Unknown { .. } => None,
    }
}

pub(crate) fn resolve_clock<C: Clock + ?Sized>(
    clock: &C,
    claimed_at: UtcInstant,
) -> (UtcInstant, bool) {
    match clock.now() {
        Ok(ts) => (ts, true),
        Err(_) => (claimed_at, false),
    }
}

pub(crate) async fn finish_order_dispatch<L, C>(
    ledger: &L,
    ctx: BitgetDispatchRecordCtx<'_>,
    order_currency: &Currency,
    dispatch: Result<BitgetOrderDispatchOutcome, BitgetOrderError>,
    clock: &C,
) -> BitgetOrderSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let (observed_at, clock_ok) = resolve_clock(clock, ctx.claimed_at);
    let (mut outcome, attempt) = map_order_attempt(
        clock_ok,
        dispatch,
        ctx.requested_qty,
        order_currency,
        observed_at,
    );
    let record = match ledger
        .record_outcome(ctx.intent_key, ctx.attempt_id, &attempt)
        .await
    {
        Ok(rec) => Some(Box::new(rec)),
        Err(err) => {
            outcome = BitgetOrderDispatchOutcome::Unknown {
                reason: format!("bitget_ledger_record_outcome_failed:{}", err.reason),
                rate_limit: None,
            };
            None
        }
    };
    BitgetOrderSubmitOutcome::Dispatched {
        attempt_id: ctx.attempt_id,
        client_order_id: ctx.client_order_id,
        outcome,
        record,
    }
}

fn map_order_attempt(
    clock_ok: bool,
    dispatch: Result<BitgetOrderDispatchOutcome, BitgetOrderError>,
    requested_qty: &Qty,
    order_currency: &Currency,
    observed_at: UtcInstant,
) -> (BitgetOrderDispatchOutcome, AttemptOutcome) {
    if !clock_ok {
        return unknown_order("post_dispatch_clock_failure".to_owned(), observed_at);
    }
    match dispatch {
        Ok(BitgetOrderDispatchOutcome::Accepted {
            order_id,
            client_oid,
            unit,
            requested_base_qty,
            requested_quote_amount,
            attached_exits_pending,
            used_uta_v3,
        }) => {
            let attempt = accepted_order_attempt(
                unit,
                &order_id,
                requested_qty,
                requested_quote_amount,
                order_currency,
                observed_at,
            );
            (
                BitgetOrderDispatchOutcome::Accepted {
                    order_id,
                    client_oid,
                    unit,
                    requested_base_qty,
                    requested_quote_amount,
                    attached_exits_pending,
                    used_uta_v3,
                },
                attempt,
            )
        }
        Ok(BitgetOrderDispatchOutcome::Rejected {
            code,
            msg,
            error_kind,
        }) => rejected_order(code, msg, error_kind, observed_at),
        Ok(BitgetOrderDispatchOutcome::Unknown { reason, rate_limit }) => (
            BitgetOrderDispatchOutcome::Unknown {
                reason: reason.clone(),
                rate_limit,
            },
            AttemptOutcome::Unknown {
                reason,
                observed_at,
            },
        ),
        Err(err) => {
            let reason = format!("post_claim_not_sent:{err}");
            (
                BitgetOrderDispatchOutcome::Unknown {
                    reason: reason.clone(),
                    rate_limit: None,
                },
                AttemptOutcome::NotSent {
                    reason,
                    observed_at,
                },
            )
        }
    }
}

fn accepted_order_attempt(
    unit: BitgetOrderUnit,
    order_id: &str,
    requested_qty: &Qty,
    requested_quote_amount: Option<rust_decimal::Decimal>,
    order_currency: &Currency,
    observed_at: UtcInstant,
) -> AttemptOutcome {
    match unit {
        BitgetOrderUnit::BaseCoin => AttemptOutcome::Accepted {
            vendor_id: order_id.to_owned(),
            accepted_qty: requested_qty.clone(),
            observed_at,
        },
        BitgetOrderUnit::QuoteCoin => {
            let quote_str = requested_quote_amount
                .map(bitget_format_plain_decimal)
                .unwrap_or_else(|| requested_qty.value());
            AttemptOutcome::Unknown {
                reason: format!(
                    "{BITGET_QUOTE_COIN_ACCEPTED_PREFIX}{order_id}:{quote_str}:{}",
                    order_currency.as_str()
                ),
                observed_at,
            }
        }
    }
}

fn rejected_order(
    code: String,
    msg: String,
    error_kind: crate::adapters::bitget::errors::BitgetErrorKind,
    observed_at: UtcInstant,
) -> (BitgetOrderDispatchOutcome, AttemptOutcome) {
    let reason = format!("bitget_code_{code}_{}", error_kind.as_code_str());
    (
        BitgetOrderDispatchOutcome::Rejected {
            code,
            msg,
            error_kind,
        },
        AttemptOutcome::Rejected {
            reason,
            observed_at,
        },
    )
}

fn unknown_order(
    reason: String,
    observed_at: UtcInstant,
) -> (BitgetOrderDispatchOutcome, AttemptOutcome) {
    (
        BitgetOrderDispatchOutcome::Unknown {
            reason: reason.clone(),
            rate_limit: None,
        },
        AttemptOutcome::Unknown {
            reason,
            observed_at,
        },
    )
}

pub(crate) async fn finish_cancel_dispatch<L, C>(
    ledger: &L,
    ctx: BitgetDispatchRecordCtx<'_>,
    dispatch: Result<BitgetCancelOutcome, BitgetOrderError>,
    clock: &C,
) -> BitgetCancelSubmitOutcome
where
    L: CancelLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let (observed_at, clock_ok) = resolve_clock(clock, ctx.claimed_at);
    let (mut outcome, is_not_sent) = match (clock_ok, dispatch) {
        (false, _) => (
            BitgetCancelOutcome::Unknown {
                reason: "post_dispatch_clock_failure".to_owned(),
                rate_limit: None,
            },
            false,
        ),
        (true, Ok(out)) => (out, false),
        (true, Err(err)) => (
            BitgetCancelOutcome::Unknown {
                reason: format!("post_claim_not_sent:{err}"),
                rate_limit: None,
            },
            true,
        ),
    };
    let saved = persist_cancel_state(ledger, &ctx, &outcome, is_not_sent, observed_at).await;
    let record = match saved {
        Ok(rec) => Some(Box::new(rec)),
        Err(err) => {
            outcome = BitgetCancelOutcome::Unknown {
                reason: format!("bitget_ledger_record_outcome_failed:{}", err.reason),
                rate_limit: None,
            };
            None
        }
    };
    BitgetCancelSubmitOutcome::Dispatched {
        attempt_id: ctx.attempt_id,
        client_order_id: ctx.client_order_id,
        outcome,
        record,
    }
}

async fn persist_cancel_state<L: CancelLedgerPort + ?Sized>(
    ledger: &L,
    ctx: &BitgetDispatchRecordCtx<'_>,
    outcome: &BitgetCancelOutcome,
    is_not_sent: bool,
    observed_at: UtcInstant,
) -> Result<crate::order::LedgerRecord, LedgerError> {
    match outcome {
        BitgetCancelOutcome::CancelPendingReconcile { order_id, .. } => {
            let sent = MarkCancelSentRequest {
                attempt_id: ctx.attempt_id,
                vendor_id: format!("{BITGET_CANCEL_VENDOR_PREFIX}{order_id}"),
                accepted_qty: ctx.requested_qty.clone(),
                observed_at,
            };
            ledger.mark_cancel_sent(ctx.intent_key, &sent).await?;
            ledger
                .load_record(ctx.intent_key)
                .await?
                .ok_or_else(|| LedgerError::new("bitget_cancel_record_missing_after_mark"))
        }
        BitgetCancelOutcome::Rejected {
            code, error_kind, ..
        } => {
            let attempt = AttemptOutcome::Rejected {
                reason: format!("bitget_code_{code}_{}", error_kind.as_code_str()),
                observed_at,
            };
            ledger
                .record_outcome(ctx.intent_key, ctx.attempt_id, &attempt)
                .await
        }
        BitgetCancelOutcome::Unknown { reason, .. } => {
            let attempt = if is_not_sent {
                AttemptOutcome::NotSent {
                    reason: reason.clone(),
                    observed_at,
                }
            } else {
                AttemptOutcome::Unknown {
                    reason: reason.clone(),
                    observed_at,
                }
            };
            ledger
                .record_outcome(ctx.intent_key, ctx.attempt_id, &attempt)
                .await
        }
    }
}
