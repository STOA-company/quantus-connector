//! Atomic ledger claim, cancel original-order pre-check, and outcome persistence for LS writes.
use std::collections::BTreeSet;

use qb_types::{
    time::{Clock, UtcInstant},
    Currency, Qty,
};
use rust_decimal::Decimal;

use crate::{
    adapters::ls::{
        errors::LsOrderError,
        order::{LsCancelOrderRequest, LsOrderDispatchOutcome, LsOrderSubmitOutcome},
        order_client_id::{
            is_ls_cancel_client_order_id, parse_ls_recorded_order_tag, LsCancelPriorBaseline,
            LsRecordedOrderTag,
        },
        order_gate::LsWriteGuard,
        order_validate::ValidatedLsCancel,
        parse::{canonical_ls_order_id, normalize_input_symbol, parse_positive_whole_qty},
        reconcile_snapshot::prior_record_vendor_id,
    },
    core::{parse_strict_decimal, Market, Scope},
    order::{
        AttemptOutcome, ClaimDecision, ClaimRequest, IntentKey, LedgerRecord, OrderLedgerPort,
        PayloadFingerprint,
    },
    order_gate::PayloadConflict,
    reconcile::ReconcileStatus,
};

pub(crate) enum LsClaimSlot {
    Acquired(u64),
    Existing(Box<LedgerRecord>),
}

pub(crate) async fn check_existing_ls_intent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    intent_key: &IntentKey,
    fingerprint: &PayloadFingerprint,
) -> Result<Option<Box<LedgerRecord>>, LsOrderError> {
    match ledger.load_record(intent_key).await {
        Ok(Some(existing)) => {
            if &existing.fingerprint == fingerprint {
                Ok(Some(Box::new(existing)))
            } else {
                Err(LsOrderError::Conflict(Box::new(PayloadConflict {
                    intent_key: intent_key.clone(),
                    existing_fingerprint: existing.fingerprint,
                    requested_fingerprint: fingerprint.clone(),
                })))
            }
        }
        Ok(None) => Ok(None),
        Err(err) => Err(LsOrderError::ledger_unavailable(err.reason)),
    }
}

/// Pre-checks the original order in the durable ledger before any HTTP call or cancel claim.
pub(crate) async fn verify_original_order_in_ledger<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    request: &LsCancelOrderRequest,
    validated: &ValidatedLsCancel,
) -> Result<LedgerRecord, LsOrderError> {
    let orig = match ledger.load_record(&request.original_intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return Err(LsOrderError::pre_send_rejected(
                "ls_cancel_original_intent_not_found",
            ));
        }
        Err(err) => return Err(LsOrderError::ledger_unavailable(err.reason)),
    };
    verify_original_order_record(&orig, scope, validated)?;
    Ok(orig)
}

/// Pure local-ledger verification of original-order identity, market/venue, cancel-intent
/// exclusion, confirmed `vendor_id`, and remaining cancellable quantity (0 HTTP).
pub(crate) fn verify_original_order_record(
    orig: &LedgerRecord,
    scope: &Scope,
    validated: &ValidatedLsCancel,
) -> Result<(), LsOrderError> {
    if is_ls_cancel_client_order_id(&orig.client_order_id) {
        return Err(LsOrderError::pre_send_rejected(
            "ls_cancel_target_is_cancel_intent",
        ));
    }
    if orig.intent_key.account_id != scope.account_ref {
        return Err(LsOrderError::pre_send_rejected(
            "ls_cancel_account_mismatch",
        ));
    }
    let Some(orig_sym) = normalize_input_symbol(scope.market, &orig.intent_key.instrument_id)
    else {
        return Err(LsOrderError::pre_send_rejected(
            "ls_cancel_invalid_ledger_symbol",
        ));
    };
    if orig_sym != validated.norm_symbol {
        return Err(LsOrderError::pre_send_rejected("ls_cancel_symbol_mismatch"));
    }
    if orig.order_currency != validated.currency {
        return Err(LsOrderError::pre_send_rejected(
            "ls_cancel_currency_mismatch",
        ));
    }
    verify_recorded_market_and_venue(orig, scope.market, validated)?;
    if orig
        .reconciled
        .as_ref()
        .is_some_and(|snap| snap.status == ReconcileStatus::Closed)
    {
        return Err(LsOrderError::pre_send_rejected(
            "ls_cancel_order_already_closed",
        ));
    }
    let Some(known_canonical) = prior_record_vendor_id(orig).and_then(canonical_ls_order_id) else {
        return Err(LsOrderError::pre_send_rejected(
            "ls_cancel_original_order_unconfirmed",
        ));
    };
    if known_canonical != validated.canonical_order_id {
        return Err(LsOrderError::pre_send_rejected(
            "ls_cancel_order_id_mismatch",
        ));
    }
    let max_cancellable = match &orig.reconciled {
        Some(snap) => parse_positive_whole_qty(&snap.open_remaining, "ls_cancel_no_remaining")
            .map_err(LsOrderError::pre_send_rejected)?,
        None => parse_positive_whole_qty(&orig.requested_qty, "ls_cancel_invalid_ledger_qty")
            .map_err(LsOrderError::pre_send_rejected)?,
    };
    if validated.qty_u64 > max_cancellable {
        return Err(LsOrderError::pre_send_rejected(
            "ls_cancel_qty_exceeds_remaining",
        ));
    }
    Ok(())
}

fn verify_recorded_market_and_venue(
    orig: &LedgerRecord,
    market: Market,
    validated: &ValidatedLsCancel,
) -> Result<(), LsOrderError> {
    match (market, parse_ls_recorded_order_tag(&orig.client_order_id)) {
        (Market::Kr, Some(LsRecordedOrderTag::Us(_)))
        | (Market::Us, Some(LsRecordedOrderTag::Kr)) => {
            Err(LsOrderError::pre_send_rejected("ls_cancel_market_mismatch"))
        }
        (Market::Us, None) => Err(LsOrderError::pre_send_rejected(
            "ls_us_cancel_original_venue_unverified",
        )),
        (Market::Us, Some(LsRecordedOrderTag::Us(orig_venue)))
            if validated.us_venue != Some(orig_venue) =>
        {
            Err(LsOrderError::pre_send_rejected(
                "ls_us_cancel_venue_mismatch",
            ))
        }
        (Market::Kr, Some(LsRecordedOrderTag::Kr) | None)
        | (Market::Us, Some(LsRecordedOrderTag::Us(_))) => Ok(()),
        (Market::Crypto, _) => Err(LsOrderError::pre_send_rejected("unsupported_market")),
    }
}

/// Extracts the pre-dispatch confirmed-cancel baseline from the original order's persisted
/// reconciliation snapshot so a subsequent `Unknown` cancel cannot reuse prior partial cancels.
pub(crate) fn extract_cancel_prior_baseline(
    orig: &LedgerRecord,
) -> Result<LsCancelPriorBaseline, LsOrderError> {
    let Some(snap) = &orig.reconciled else {
        return Ok(LsCancelPriorBaseline::default());
    };
    let dec = parse_strict_decimal(&snap.confirmed_cancelled.value())
        .filter(|d| *d >= Decimal::ZERO && d.fract().is_zero())
        .ok_or_else(|| LsOrderError::pre_send_rejected("ls_cancel_corrupt_prior_cancelled_qty"))?;
    let confirmed_cancelled = u64::try_from(dec)
        .map_err(|_| LsOrderError::pre_send_rejected("ls_cancel_corrupt_prior_cancelled_qty"))?;
    let mut cancel_ids = BTreeSet::new();
    for raw_id in snap.cancels.keys() {
        let canonical = canonical_ls_order_id(raw_id)
            .ok_or_else(|| LsOrderError::pre_send_rejected("ls_cancel_corrupt_prior_cancel_id"))?;
        cancel_ids.insert(canonical);
    }
    Ok(LsCancelPriorBaseline {
        confirmed_cancelled,
        cancel_ids,
    })
}

pub(crate) fn ls_claim_request(
    guard: &LsWriteGuard<'_>,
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

pub(crate) fn resolve_ls_claim(
    claim: &ClaimRequest,
    result: Result<ClaimDecision, crate::LedgerError>,
) -> Result<LsClaimSlot, LsOrderError> {
    match result {
        Ok(ClaimDecision::Claimed { attempt_id }) => Ok(LsClaimSlot::Acquired(attempt_id)),
        Ok(ClaimDecision::AlreadyClaimed(record)) => Ok(LsClaimSlot::Existing(record)),
        Ok(ClaimDecision::Conflict {
            existing_fingerprint,
        }) => Err(LsOrderError::Conflict(Box::new(PayloadConflict {
            intent_key: claim.intent_key.clone(),
            existing_fingerprint,
            requested_fingerprint: claim.fingerprint.clone(),
        }))),
        Ok(ClaimDecision::GenerationMismatch { expected, actual }) => {
            Err(LsOrderError::policy_rejected(format!(
                "ledger_generation_mismatch_expected_{expected}_actual_{actual}"
            )))
        }
        Err(err) => Err(LsOrderError::ledger_unavailable(err.reason)),
    }
}

pub(crate) async fn record_order_outcome<L, C>(
    ledger: &L,
    intent_key: &IntentKey,
    attempt_id: u64,
    client_order_id: String,
    outcome: LsOrderDispatchOutcome,
    claimed_at: UtcInstant,
    clock: &C,
) -> LsOrderSubmitOutcome
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let observed_at = clock.now().unwrap_or(claimed_at);
    let attempt = match &outcome {
        LsOrderDispatchOutcome::Accepted(receipt) => AttemptOutcome::Accepted {
            vendor_id: receipt.order_id.clone(),
            accepted_qty: receipt.quantity.clone(),
            observed_at: receipt.observed_at,
        },
        LsOrderDispatchOutcome::NotSent { reason } => AttemptOutcome::NotSent {
            reason: reason.clone(),
            observed_at,
        },
        LsOrderDispatchOutcome::Unknown { reason } => AttemptOutcome::Unknown {
            reason: reason.clone(),
            observed_at,
        },
    };
    match ledger
        .record_outcome(intent_key, attempt_id, &attempt)
        .await
    {
        Ok(record) => LsOrderSubmitOutcome::Dispatched {
            attempt_id,
            client_order_id,
            outcome,
            record: Some(Box::new(record)),
        },
        Err(err) => LsOrderSubmitOutcome::Dispatched {
            attempt_id,
            client_order_id,
            outcome: LsOrderDispatchOutcome::Unknown {
                reason: format!("ls_ledger_record_outcome_failed:{}", err.reason),
            },
            record: None,
        },
    }
}
