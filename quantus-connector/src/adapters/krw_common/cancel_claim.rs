//! Fail-closed cancel claim bound to the verified original order (Upbit, Bithumb, Korbit).
//!
//! A cancel never records a blind `qty=0` row. The claimed quantity is the parent's open
//! remaining quantity (reconciled snapshot first, otherwise the originally requested quantity),
//! and the cancel's side and symbol must match the parent ledger record exactly.
use qb_types::Qty;
use rust_decimal::Decimal;

use crate::{
    adapters::krw_common::{
        order::{KrwCancelOrderRequest, KrwOrderError},
        order_gate::KrwWriteGuard,
        order_ledger::{interpret_claim, KrwClaimSlot},
    },
    order::{ClaimRequest, LedgerRecord},
    CancelAttributionMode, CancelClaimRequest, CancelLedgerPort,
};

fn positive(qty: &Qty) -> Option<Decimal> {
    Decimal::from_str_exact(&qty.value())
        .ok()
        .filter(|value| *value > Decimal::ZERO)
}

/// Returns the parent's open remaining quantity, or `{venue}_cancel_parent_mismatch` when the
/// remaining quantity is not positive, exceeds the original request, or the cancel's side or
/// symbol differs from the original order.
pub(crate) fn krw_cancel_remaining_qty(
    guard: &KrwWriteGuard<'_>,
    request: &KrwCancelOrderRequest,
    parent: &LedgerRecord,
    canonical_symbol: &str,
) -> Result<Qty, KrwOrderError> {
    let remaining = parent.reconciled.as_ref().map_or_else(
        || parent.requested_qty.clone(),
        |s| s.open_remaining.clone(),
    );
    let within_original = positive(&remaining)
        .zip(positive(&parent.requested_qty))
        .is_some_and(|(open, original)| open <= original);
    let cancel = guard.intent_key;
    let identity_matches = parent.intent_key == request.original_intent_key
        && cancel.side == parent.intent_key.side
        && cancel.instrument_id == canonical_symbol
        && parent.intent_key.instrument_id == canonical_symbol;
    if !within_original || !identity_matches {
        return Err(KrwOrderError::pre_send_rejected(format!(
            "{}_cancel_parent_mismatch",
            guard.scope.venue.as_wire_str()
        )));
    }
    Ok(remaining)
}

/// Claims the cancel through [`CancelLedgerPort`] so the store links it to its parent with
/// cumulative attribution instead of an unlinked zero-quantity intent.
pub(crate) async fn claim_krw_cancel<L: CancelLedgerPort + ?Sized>(
    ledger: &L,
    guard: &KrwWriteGuard<'_>,
    request: &KrwCancelOrderRequest,
    claim: ClaimRequest,
) -> Result<KrwClaimSlot, KrwOrderError> {
    let fingerprint = claim.fingerprint.clone();
    let input = CancelClaimRequest {
        claim,
        parent_key: request.original_intent_key.clone(),
        attribution_mode: CancelAttributionMode::Cumulative,
        lease_secs: None,
    };
    interpret_claim(
        guard,
        fingerprint,
        ledger.claim_cancel_sending(&input).await,
    )
}
