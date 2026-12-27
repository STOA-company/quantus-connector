//! Pre-send ledger binding checks and atomic `claim_sending` for Binance write operations.
use qb_types::{time::UtcInstant, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::binance::{
        order::{
            BinanceAttachedExitRequest, BinanceCancelAlgoOrderRequest, BinanceCancelOrderRequest,
        },
        order_gate::BinanceWriteGuard,
        order_outcomes::BinanceOrderError,
        order_validate::BinanceNotionalSummary,
    },
    core::{parse_strict_decimal, Scope},
    order::{
        ClaimDecision, ClaimRequest, IntentKey, LedgerRecord, LedgerState, OrderLedgerPort,
        PayloadFingerprint,
    },
    order_gate::PayloadConflict,
    reconcile::ReconcileStatus,
};

pub(crate) enum BinanceClaimSlot {
    Acquired(u64),
    Existing(Box<LedgerRecord>),
}

pub(crate) struct BinanceDispatchRecordCtx<'a> {
    pub(crate) intent_key: &'a IntentKey,
    pub(crate) attempt_id: u64,
    pub(crate) client_order_id: String,
    pub(crate) requested_qty: &'a Qty,
    pub(crate) claimed_at: UtcInstant,
}

/// Verifies the target order of a single cancel exists in `OrderLedgerPort`, matches scope/IDs,
/// and is not already reconciled `Closed`.
pub(crate) async fn verify_original_order_in_ledger<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    request: &BinanceCancelOrderRequest,
    canonical_symbol: &str,
) -> Result<(), BinanceOrderError> {
    verify_confirmed_target_in_ledger(
        ledger,
        scope,
        &request.original_intent_key,
        canonical_symbol,
        &request.order_id,
        request.orig_client_order_id.as_deref(),
        "binance_cancel",
    )
    .await
}

/// Verifies the target protective exit leg of a single algo cancel exists in `OrderLedgerPort`.
pub(crate) async fn verify_original_algo_order_in_ledger<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    request: &BinanceCancelAlgoOrderRequest,
    canonical_symbol: &str,
) -> Result<(), BinanceOrderError> {
    verify_confirmed_target_in_ledger(
        ledger,
        scope,
        &request.original_exit_intent_key,
        canonical_symbol,
        &request.algo_id,
        request.client_algo_id.as_deref(),
        "binance_cancel_algo",
    )
    .await
}

async fn verify_confirmed_target_in_ledger<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    orig_key: &IntentKey,
    canonical_symbol: &str,
    expected_vendor_id: &str,
    expected_client_id: Option<&str>,
    prefix: &str,
) -> Result<(), BinanceOrderError> {
    let orig = load_required_record(ledger, orig_key, prefix).await?;
    if orig.intent_key.account_id != scope.account_ref {
        return Err(BinanceOrderError::pre_send_rejected(format!(
            "{prefix}_account_mismatch"
        )));
    }
    if orig.intent_key.instrument_id != canonical_symbol {
        return Err(BinanceOrderError::pre_send_rejected(format!(
            "{prefix}_symbol_mismatch"
        )));
    }
    if orig
        .reconciled
        .as_ref()
        .is_some_and(|snap| snap.status == ReconcileStatus::Closed)
    {
        return Err(BinanceOrderError::pre_send_rejected(format!(
            "{prefix}_order_already_closed"
        )));
    }
    let Some(vendor_id) = confirmed_vendor_id(&orig) else {
        return Err(BinanceOrderError::pre_send_rejected(format!(
            "{prefix}_original_order_unconfirmed"
        )));
    };
    if vendor_id != expected_vendor_id {
        return Err(BinanceOrderError::pre_send_rejected(format!(
            "{prefix}_order_id_mismatch"
        )));
    }
    if expected_client_id.is_some_and(|cid| cid != orig.client_order_id) {
        return Err(BinanceOrderError::pre_send_rejected(format!(
            "{prefix}_client_id_mismatch"
        )));
    }
    Ok(())
}

/// Verifies the parent entry order exists in `OrderLedgerPort`, matches scope/client ID/order ID,
/// and bounds the attached exit quantity to `<= parent_qty`.
pub(crate) async fn verify_parent_order_for_exit<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    request: &BinanceAttachedExitRequest,
    canonical_symbol: &str,
) -> Result<(), BinanceOrderError> {
    let parent =
        load_required_record(ledger, &request.parent_intent_key, "binance_attached_exit").await?;
    if parent.intent_key.account_id != scope.account_ref {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_attached_exit_account_mismatch",
        ));
    }
    if parent.intent_key.instrument_id != canonical_symbol {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_attached_exit_symbol_mismatch",
        ));
    }
    if parent.client_order_id != request.parent_client_order_id {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_attached_exit_parent_client_id_mismatch",
        ));
    }
    let Some(parent_vendor_id) = confirmed_vendor_id(&parent) else {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_attached_exit_parent_unconfirmed",
        ));
    };
    if request
        .parent_order_id
        .as_deref()
        .is_some_and(|expected| expected != parent_vendor_id)
    {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_attached_exit_parent_order_id_mismatch",
        ));
    }
    let parent_qty = confirmed_parent_qty(&parent)?;
    if request.quantity > parent_qty {
        return Err(BinanceOrderError::pre_send_rejected(
            "binance_attached_exit_qty_exceeds_parent",
        ));
    }
    Ok(())
}

pub(crate) async fn claim_binance_intent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    guard: &BinanceWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    client_order_id: &str,
    notional: &BinanceNotionalSummary,
    claimed_at: UtcInstant,
) -> Result<BinanceClaimSlot, BinanceOrderError> {
    let claim = ClaimRequest {
        intent_key: guard.intent_key.clone(),
        fingerprint: fingerprint.clone(),
        client_order_id: client_order_id.to_owned(),
        requested_qty: notional.requested_qty.clone(),
        order_currency: notional.currency.clone(),
        generation: guard.policy.generation,
        claimed_at,
    };
    match ledger.claim_sending(&claim).await {
        Ok(ClaimDecision::Claimed { attempt_id }) => Ok(BinanceClaimSlot::Acquired(attempt_id)),
        Ok(ClaimDecision::AlreadyClaimed(record)) => Ok(BinanceClaimSlot::Existing(record)),
        Ok(ClaimDecision::Conflict {
            existing_fingerprint,
        }) => Err(BinanceOrderError::Conflict(Box::new(PayloadConflict {
            intent_key: guard.intent_key.clone(),
            existing_fingerprint,
            requested_fingerprint: fingerprint.clone(),
        }))),
        Ok(ClaimDecision::GenerationMismatch { expected, actual }) => {
            Err(BinanceOrderError::policy_rejected(format!(
                "ledger_generation_mismatch_expected_{expected}_actual_{actual}"
            )))
        }
        Err(err) => Err(BinanceOrderError::LedgerUnavailable { reason: err.reason }),
    }
}

async fn load_required_record<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    key: &IntentKey,
    prefix: &str,
) -> Result<LedgerRecord, BinanceOrderError> {
    match ledger.load_record(key).await {
        Ok(Some(rec)) => Ok(rec),
        Ok(None) => Err(BinanceOrderError::pre_send_rejected(format!(
            "{prefix}_original_order_not_in_ledger"
        ))),
        Err(err) => Err(BinanceOrderError::LedgerUnavailable { reason: err.reason }),
    }
}

fn confirmed_vendor_id(record: &LedgerRecord) -> Option<&str> {
    record
        .reconciled
        .as_ref()
        .map(|snap| snap.vendor_id.as_str())
        .or(match &record.state {
            LedgerState::Accepted { vendor_id, .. } => Some(vendor_id.as_str()),
            LedgerState::Sending
            | LedgerState::NotSent { .. }
            | LedgerState::Rejected { .. }
            | LedgerState::Unknown { .. } => None,
        })
}

fn confirmed_parent_qty(record: &LedgerRecord) -> Result<Decimal, BinanceOrderError> {
    let raw = if let Some(snap) = &record.reconciled {
        snap.accepted_qty.value()
    } else if let LedgerState::Accepted { accepted_qty, .. } = &record.state {
        accepted_qty.value()
    } else {
        record.requested_qty.value()
    };
    parse_strict_decimal(&raw)
        .filter(|v| *v > Decimal::ZERO)
        .ok_or_else(|| {
            BinanceOrderError::pre_send_rejected("binance_attached_exit_corrupt_parent_qty")
        })
}
