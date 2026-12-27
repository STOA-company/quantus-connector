//! Atomic `OrderLedgerPort` / `CancelLedgerPort` claims, parent checks, and outcome persistence.
use std::collections::BTreeSet;

use qb_types::{time::UtcInstant, Currency, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::bitget::{
        order::{
            BitgetAttachedExitRequest, BitgetCancelAlgoOrderRequest, BitgetCancelOrderRequest,
            BitgetOrderError,
        },
        order_fingerprint::BitgetNotionalSummary,
        order_gate::BitgetWriteGuard,
    },
    cancel_ledger::{CancelAttributionMode, CancelClaimRequest, CancelLedgerPort},
    core::{parse_strict_decimal, Scope},
    order::{
        ClaimDecision, ClaimRequest, IntentKey, LedgerError, LedgerRecord, LedgerState,
        OrderLedgerPort, PayloadFingerprint,
    },
    order_gate::PayloadConflict,
    reconcile::ReconcileStatus,
};

pub(crate) enum BitgetClaimSlot {
    Acquired(u64),
    Existing(Box<LedgerRecord>),
}

pub(crate) struct BitgetDispatchRecordCtx<'a> {
    pub(crate) intent_key: &'a IntentKey,
    pub(crate) attempt_id: u64,
    pub(crate) client_order_id: String,
    pub(crate) requested_qty: &'a Qty,
    pub(crate) claimed_at: UtcInstant,
}

pub(crate) struct VerifiedParentOrder {
    pub(crate) requested_qty: Qty,
    pub(crate) order_currency: Currency,
}

pub(crate) async fn verify_original_order_in_ledger<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    request: &BitgetCancelOrderRequest,
    canonical_symbol: &str,
) -> Result<VerifiedParentOrder, BitgetOrderError> {
    let orig = load_confirmed_parent(
        ledger,
        &request.original_intent_key,
        scope,
        canonical_symbol,
        &request.order_id,
        "bitget_cancel",
    )
    .await?;
    if orig
        .reconciled
        .as_ref()
        .is_some_and(|snap| snap.status == ReconcileStatus::Closed)
    {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_cancel_order_already_closed",
        ));
    }
    Ok(VerifiedParentOrder {
        requested_qty: orig.requested_qty,
        order_currency: orig.order_currency,
    })
}

pub(crate) async fn verify_parent_order_for_exit<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    exit_intent_key: &IntentKey,
    request: &BitgetAttachedExitRequest,
    in_memory_prior_keys: &[IntentKey],
    canonical_symbol: &str,
) -> Result<(), BitgetOrderError> {
    let orig = load_confirmed_parent(
        ledger,
        &request.parent_intent_key,
        scope,
        canonical_symbol,
        &request.parent_order_id,
        "bitget_exit",
    )
    .await?;
    if orig.client_order_id != request.parent_client_oid {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_exit_parent_client_oid_mismatch",
        ));
    }
    if orig.intent_key.side != request.entry_side {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_exit_parent_side_mismatch",
        ));
    }
    let Some(reconciled) = orig.reconciled.as_ref() else {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_exit_parent_not_reconciled",
        ));
    };
    let confirmed_filled = parse_strict_decimal(&reconciled.cumulative_filled.value())
        .filter(|qty| *qty >= Decimal::ZERO)
        .ok_or_else(|| BitgetOrderError::pre_send_rejected("bitget_exit_corrupt_parent_filled"))?;
    if confirmed_filled <= Decimal::ZERO {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_exit_parent_unfilled",
        ));
    }
    if request.cumulative_filled_qty != confirmed_filled {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_exit_cum_filled_mismatch_parent",
        ));
    }
    let ledger_protected = sum_prior_exit_protected_qty(
        ledger,
        scope,
        exit_intent_key,
        request,
        in_memory_prior_keys,
        canonical_symbol,
    )
    .await?;
    let total_protected = ledger_protected
        .checked_add(request.already_protected_qty)
        .ok_or_else(|| BitgetOrderError::pre_send_rejected("bitget_exit_protected_qty_overflow"))?;
    let remaining = confirmed_filled
        .checked_sub(total_protected)
        .ok_or_else(|| BitgetOrderError::pre_send_rejected("bitget_exit_protected_qty_overflow"))?;
    if remaining <= Decimal::ZERO {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_exit_already_fully_protected",
        ));
    }
    if request.qty > remaining {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_exit_qty_exceeds_unprotected_fill",
        ));
    }
    Ok(())
}

async fn sum_prior_exit_protected_qty<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    exit_intent_key: &IntentKey,
    request: &BitgetAttachedExitRequest,
    in_memory_prior_keys: &[IntentKey],
    canonical_symbol: &str,
) -> Result<Decimal, BitgetOrderError> {
    let mut explicit = BTreeSet::new();
    for key in &request.prior_exit_intent_keys {
        if key == exit_intent_key || key == &request.parent_intent_key {
            return Err(BitgetOrderError::pre_send_rejected(
                "bitget_exit_invalid_prior_leg_key",
            ));
        }
        if !explicit.insert(key.clone()) {
            return Err(BitgetOrderError::pre_send_rejected(
                "bitget_exit_duplicate_prior_leg_key",
            ));
        }
    }
    let mut all_keys = explicit.clone();
    for key in in_memory_prior_keys {
        if key != exit_intent_key && key != &request.parent_intent_key {
            all_keys.insert(key.clone());
        }
    }
    let mut total = Decimal::ZERO;
    for key in &all_keys {
        let rec = match ledger.load_record(key).await {
            Ok(Some(r)) => r,
            Ok(None) if explicit.contains(key) => {
                return Err(BitgetOrderError::pre_send_rejected(
                    "bitget_exit_prior_leg_not_in_ledger",
                ));
            }
            Ok(None) => continue,
            Err(err) => return Err(BitgetOrderError::LedgerUnavailable { reason: err.reason }),
        };
        if rec.intent_key.account_id != scope.account_ref
            || rec.intent_key.instrument_id != canonical_symbol
        {
            return Err(BitgetOrderError::pre_send_rejected(
                "bitget_exit_prior_leg_scope_mismatch",
            ));
        }
        let qty = active_exit_leg_qty(&rec)?;
        total = total.checked_add(qty).ok_or_else(|| {
            BitgetOrderError::pre_send_rejected("bitget_exit_protected_qty_overflow")
        })?;
    }
    Ok(total)
}

fn active_exit_leg_qty(rec: &LedgerRecord) -> Result<Decimal, BitgetOrderError> {
    if let Some(snap) = rec.reconciled.as_ref() {
        let open = parse_strict_decimal(&snap.open_remaining.value()).ok_or_else(|| {
            BitgetOrderError::pre_send_rejected("bitget_exit_corrupt_prior_leg_qty")
        })?;
        let filled = parse_strict_decimal(&snap.cumulative_filled.value()).ok_or_else(|| {
            BitgetOrderError::pre_send_rejected("bitget_exit_corrupt_prior_leg_qty")
        })?;
        return open.checked_add(filled).ok_or_else(|| {
            BitgetOrderError::pre_send_rejected("bitget_exit_protected_qty_overflow")
        });
    }
    match &rec.state {
        LedgerState::Accepted { accepted_qty, .. } => parse_strict_decimal(&accepted_qty.value())
            .filter(|q| *q >= Decimal::ZERO)
            .ok_or_else(|| {
                BitgetOrderError::pre_send_rejected("bitget_exit_corrupt_prior_leg_qty")
            }),
        LedgerState::NotSent { .. } | LedgerState::Rejected { .. } => Ok(Decimal::ZERO),
        LedgerState::Sending | LedgerState::Unknown { .. } => Err(
            BitgetOrderError::pre_send_rejected("bitget_exit_prior_leg_pending_or_unknown"),
        ),
    }
}

pub(crate) async fn verify_original_algo_in_ledger<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    request: &BitgetCancelAlgoOrderRequest,
    canonical_symbol: &str,
) -> Result<(), BitgetOrderError> {
    drop(
        load_confirmed_parent(
            ledger,
            &request.original_exit_intent_key,
            scope,
            canonical_symbol,
            &request.algo_id,
            "bitget_cancel_algo",
        )
        .await?,
    );
    Ok(())
}

async fn load_confirmed_parent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    key: &IntentKey,
    scope: &Scope,
    canonical_symbol: &str,
    expected_vendor_id: &str,
    prefix: &str,
) -> Result<LedgerRecord, BitgetOrderError> {
    let orig = match ledger.load_record(key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return Err(BitgetOrderError::pre_send_rejected(format!(
                "{prefix}_original_order_not_in_ledger"
            )));
        }
        Err(err) => return Err(BitgetOrderError::LedgerUnavailable { reason: err.reason }),
    };
    if orig.intent_key.account_id != scope.account_ref {
        return Err(BitgetOrderError::pre_send_rejected(format!(
            "{prefix}_account_mismatch"
        )));
    }
    if orig.intent_key.instrument_id != canonical_symbol {
        return Err(BitgetOrderError::pre_send_rejected(format!(
            "{prefix}_symbol_mismatch"
        )));
    }
    let known_vendor = orig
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
    let Some(vendor_id) = known_vendor else {
        return Err(BitgetOrderError::pre_send_rejected(format!(
            "{prefix}_original_order_unconfirmed"
        )));
    };
    if vendor_id != expected_vendor_id {
        return Err(BitgetOrderError::pre_send_rejected(format!(
            "{prefix}_order_id_mismatch"
        )));
    }
    Ok(orig)
}

pub(crate) async fn claim_bitget_intent<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    guard: &BitgetWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    client_order_id: &str,
    notional: &BitgetNotionalSummary,
    claimed_at: UtcInstant,
) -> Result<BitgetClaimSlot, BitgetOrderError> {
    let claim = build_claim(guard, fingerprint, client_order_id, notional, claimed_at);
    interpret_claim(
        guard.intent_key,
        fingerprint,
        ledger.claim_sending(&claim).await,
    )
}

pub(crate) async fn claim_bitget_cancel_intent<L: CancelLedgerPort + ?Sized>(
    ledger: &L,
    guard: &BitgetWriteGuard<'_>,
    parent_key: &IntentKey,
    fingerprint: &PayloadFingerprint,
    client_order_id: &str,
    parent: &VerifiedParentOrder,
    claimed_at: UtcInstant,
) -> Result<BitgetClaimSlot, BitgetOrderError> {
    let claim = ClaimRequest {
        intent_key: guard.intent_key.clone(),
        fingerprint: fingerprint.clone(),
        client_order_id: client_order_id.to_owned(),
        requested_qty: parent.requested_qty.clone(),
        order_currency: parent.order_currency.clone(),
        generation: guard.policy.generation,
        claimed_at,
    };
    let req = CancelClaimRequest {
        claim,
        parent_key: parent_key.clone(),
        attribution_mode: CancelAttributionMode::PerCancel,
        lease_secs: None,
    };
    interpret_claim(
        guard.intent_key,
        fingerprint,
        ledger.claim_cancel_sending(&req).await,
    )
}

fn build_claim(
    guard: &BitgetWriteGuard<'_>,
    fingerprint: &PayloadFingerprint,
    client_order_id: &str,
    notional: &BitgetNotionalSummary,
    claimed_at: UtcInstant,
) -> ClaimRequest {
    ClaimRequest {
        intent_key: guard.intent_key.clone(),
        fingerprint: fingerprint.clone(),
        client_order_id: client_order_id.to_owned(),
        requested_qty: notional.requested_qty.clone(),
        order_currency: notional.currency.clone(),
        generation: guard.policy.generation,
        claimed_at,
    }
}

fn interpret_claim(
    intent_key: &IntentKey,
    fingerprint: &PayloadFingerprint,
    decision: Result<ClaimDecision, LedgerError>,
) -> Result<BitgetClaimSlot, BitgetOrderError> {
    match decision {
        Ok(ClaimDecision::Claimed { attempt_id }) => Ok(BitgetClaimSlot::Acquired(attempt_id)),
        Ok(ClaimDecision::AlreadyClaimed(record)) => Ok(BitgetClaimSlot::Existing(record)),
        Ok(ClaimDecision::Conflict {
            existing_fingerprint,
        }) => Err(BitgetOrderError::Conflict(Box::new(PayloadConflict {
            intent_key: intent_key.clone(),
            existing_fingerprint,
            requested_fingerprint: fingerprint.clone(),
        }))),
        Ok(ClaimDecision::GenerationMismatch { expected, actual }) => {
            Err(BitgetOrderError::policy_rejected(format!(
                "ledger_generation_mismatch_expected_{expected}_actual_{actual}"
            )))
        }
        Err(err) => Err(BitgetOrderError::LedgerUnavailable { reason: err.reason }),
    }
}

pub(crate) use crate::adapters::bitget::order_ledger_algo::{
    finish_algo_dispatch, finish_cancel_algo_dispatch,
};
pub(crate) use crate::adapters::bitget::order_ledger_finish::{
    finish_cancel_dispatch, finish_order_dispatch,
};
