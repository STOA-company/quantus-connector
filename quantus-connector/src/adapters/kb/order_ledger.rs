//! Atomic ledger claim, cancel intent identity, and original-order binding for KB writes.
use qb_types::{time::UtcInstant, Currency, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::kb::{
        env::normalize_kb_symbol,
        errors::{KbOrderError, KB_KR_PARTIAL_CANCEL_FORBIDDEN},
        order::KbCancelOrderRequest,
        order_gate::KbWriteGuard,
        parse::currency_for_kb_market,
        reconcile::prior_kb_vendor_id,
    },
    core::{parse_strict_decimal, Market, Scope},
    order::{
        ClaimDecision, ClaimRequest, IntentKey, LedgerRecord, OrderLedgerPort, PayloadFingerprint,
    },
    order_gate::PayloadConflict,
    reconcile::ReconcileStatus,
    LedgerError,
};

/// Structural client-order-id prefix uniquely identifying KB cancel intents in `OrderLedgerPort`.
pub(crate) const KB_CANCEL_CLIENT_ORDER_ID_PREFIX: &str = "kb-cxl-";

/// Structural vendor-id prefix recorded for normal KB cancel ACK records (`"cancel:<ordr_no>"`).
pub(crate) const KB_CANCEL_VENDOR_ID_PREFIX: &str = "cancel:";

pub(crate) enum KbClaimSlot {
    Acquired(u64),
    Existing(Box<LedgerRecord>),
}

pub(crate) struct KbRecordCtx<'a> {
    pub(crate) intent_key: &'a IntentKey,
    pub(crate) attempt_id: u64,
    pub(crate) client_order_id: String,
    pub(crate) claimed_at: UtcInstant,
}

/// Derives the immutable structural `client_order_id` for a KB cancel intent (`"kb-cxl-..."`).
pub(crate) fn kb_cancel_client_order_id(intent_key: &IntentKey) -> String {
    format!(
        "{KB_CANCEL_CLIENT_ORDER_ID_PREFIX}{}",
        intent_key.client_order_id()
    )
}

/// Returns `true` iff `record` was claimed as a KB cancel intent (`"kb-cxl-"` prefix).
pub(crate) fn is_kb_cancel_record(record: &LedgerRecord) -> bool {
    record
        .client_order_id
        .starts_with(KB_CANCEL_CLIENT_ORDER_ID_PREFIX)
}

pub(crate) async fn check_existing_kb_intent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    intent_key: &IntentKey,
    fingerprint: &PayloadFingerprint,
) -> Result<Option<Box<LedgerRecord>>, KbOrderError> {
    match ledger.load_record(intent_key).await {
        Ok(Some(existing)) => {
            if &existing.fingerprint == fingerprint {
                Ok(Some(Box::new(existing)))
            } else {
                Err(KbOrderError::Conflict(Box::new(PayloadConflict {
                    intent_key: intent_key.clone(),
                    existing_fingerprint: existing.fingerprint,
                    requested_fingerprint: fingerprint.clone(),
                })))
            }
        }
        Ok(None) => Ok(None),
        Err(err) => Err(KbOrderError::ledger_unavailable(err.reason)),
    }
}

/// Verifies the original order in [`OrderLedgerPort`] before claiming or cancelling, preserving
/// exact verbatim leading-zero `vendor_id` matching and blocking cancel-intent targets.
pub(crate) async fn verify_original_order_in_ledger<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    request: &KbCancelOrderRequest,
    norm_symbol: &str,
) -> Result<(), KbOrderError> {
    let orig = match ledger.load_record(&request.original_intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return Err(KbOrderError::pre_send_rejected(
                "kb_cancel_original_intent_not_found",
            ));
        }
        Err(err) => return Err(KbOrderError::ledger_unavailable(err.reason)),
    };
    if is_kb_cancel_record(&orig) {
        return Err(KbOrderError::pre_send_rejected(
            "kb_cancel_target_is_cancel_intent",
        ));
    }
    if orig.intent_key.account_id != scope.account_ref {
        return Err(KbOrderError::pre_send_rejected(
            "kb_cancel_account_mismatch",
        ));
    }
    let Some(orig_sym) = normalize_kb_symbol(scope.market, &orig.intent_key.instrument_id) else {
        return Err(KbOrderError::pre_send_rejected(
            "kb_cancel_invalid_ledger_symbol",
        ));
    };
    if orig_sym != norm_symbol {
        return Err(KbOrderError::pre_send_rejected("kb_cancel_symbol_mismatch"));
    }
    let currency = currency_for_kb_market(scope.market).map_err(KbOrderError::pre_send_rejected)?;
    if orig.order_currency != currency {
        return Err(KbOrderError::pre_send_rejected(
            "kb_cancel_currency_mismatch",
        ));
    }
    if orig
        .reconciled
        .as_ref()
        .is_some_and(|snap| snap.status == ReconcileStatus::Closed)
    {
        return Err(KbOrderError::pre_send_rejected(
            "kb_cancel_order_already_closed",
        ));
    }
    let Some(prior_vendor) = prior_kb_vendor_id(&orig) else {
        return Err(KbOrderError::pre_send_rejected(
            "kb_cancel_original_order_unconfirmed",
        ));
    };
    if prior_vendor != request.order_id {
        return Err(KbOrderError::pre_send_rejected(
            "kb_cancel_order_id_mismatch",
        ));
    }
    if scope.market == Market::Kr {
        if let Some(snap) = &orig.reconciled {
            let filled =
                parse_strict_decimal(&snap.cumulative_filled.value()).unwrap_or(Decimal::ONE);
            if filled > Decimal::ZERO {
                return Err(KbOrderError::pre_send_rejected(
                    KB_KR_PARTIAL_CANCEL_FORBIDDEN,
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn build_kb_claim(
    guard: &KbWriteGuard<'_>,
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

pub(crate) fn interpret_kb_claim(
    claim: &ClaimRequest,
    decision: Result<ClaimDecision, LedgerError>,
) -> Result<KbClaimSlot, KbOrderError> {
    match decision {
        Ok(ClaimDecision::Claimed { attempt_id }) => Ok(KbClaimSlot::Acquired(attempt_id)),
        Ok(ClaimDecision::AlreadyClaimed(record)) => Ok(KbClaimSlot::Existing(record)),
        Ok(ClaimDecision::Conflict {
            existing_fingerprint,
        }) => Err(KbOrderError::Conflict(Box::new(PayloadConflict {
            intent_key: claim.intent_key.clone(),
            existing_fingerprint,
            requested_fingerprint: claim.fingerprint.clone(),
        }))),
        Ok(ClaimDecision::GenerationMismatch { expected, actual }) => {
            Err(KbOrderError::policy_rejected(format!(
                "ledger_generation_mismatch_expected_{expected}_actual_{actual}"
            )))
        }
        Err(err) => Err(KbOrderError::ledger_unavailable(err.reason)),
    }
}
