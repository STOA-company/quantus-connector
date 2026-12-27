//! Wire dispatch and ledger claim helpers for [`crate::SaxoOrderClient`].
use qb_http_client::Method;
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Qty,
};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    adapters::saxo::{
        http::SaxoTransport,
        order::{
            bad_req, SaxoAmendOrderRequest, SaxoCancelOrderRequest, SaxoNewOrderRequest,
            SaxoOrderDispatchOutcome, SaxoOrderError,
        },
        reject_codes::{SaxoRejectKind, SaxoWriteFailure},
        types::{SaxoOrderSnapshot, SaxoOrderStatus},
    },
    order::{
        AttemptOutcome, ClaimDecision, ClaimRequest, LedgerRecord, LedgerState, OrderLedgerPort,
        PayloadFingerprint,
    },
    reconcile::ReconcileStatus,
};

pub(crate) enum Slot {
    Claimed(u64),
    Existing(Box<LedgerRecord>),
}

pub(crate) async fn claim_slot<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    claim: &ClaimRequest,
    fingerprint: &PayloadFingerprint,
) -> Result<Slot, SaxoOrderError> {
    match ledger.claim_sending(claim).await {
        Ok(ClaimDecision::Claimed { attempt_id }) => Ok(Slot::Claimed(attempt_id)),
        Ok(ClaimDecision::AlreadyClaimed(rec)) => Ok(Slot::Existing(rec)),
        Ok(ClaimDecision::Conflict {
            existing_fingerprint,
        }) => Err(SaxoOrderError::Conflict {
            existing: existing_fingerprint,
            requested: fingerprint.clone(),
        }),
        Ok(ClaimDecision::GenerationMismatch { expected, actual }) => {
            Err(SaxoOrderError::GenerationMismatch { expected, actual })
        }
        Err(err) => Err(SaxoOrderError::LedgerUnavailable { reason: err.reason }),
    }
}

pub(crate) async fn verify_orig_in_ledger<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    account_id: &str,
    request: &SaxoCancelOrderRequest,
) -> Result<(), SaxoOrderError> {
    let orig = match ledger.load_record(&request.original_intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => return Err(bad_req("saxo_cancel_original_not_in_ledger")),
        Err(err) => return Err(SaxoOrderError::LedgerUnavailable { reason: err.reason }),
    };
    if orig.intent_key.account_id != account_id || orig.intent_key.instrument_id != request.symbol {
        return Err(bad_req("saxo_cancel_scope_mismatch"));
    }
    if orig
        .reconciled
        .as_ref()
        .is_some_and(|s| s.status == ReconcileStatus::Closed)
    {
        return Err(bad_req("saxo_cancel_order_already_closed"));
    }
    let known = orig
        .reconciled
        .as_ref()
        .map(|s| s.vendor_id.as_str())
        .or(match &orig.state {
            LedgerState::Accepted { vendor_id, .. } => Some(vendor_id.as_str()),
            LedgerState::Sending
            | LedgerState::NotSent { .. }
            | LedgerState::Rejected { .. }
            | LedgerState::Unknown { .. } => None,
        });
    match known {
        Some(v) if v == request.order_id => Ok(()),
        Some(_) => Err(bad_req("saxo_cancel_order_id_mismatch")),
        None => Err(bad_req("saxo_cancel_original_unconfirmed")),
    }
}

pub(crate) struct PlaceWire<'a> {
    pub(crate) req: &'a SaxoNewOrderRequest,
    pub(crate) ext_ref: &'a str,
    pub(crate) body: Vec<u8>,
    pub(crate) qty: &'a Qty,
    pub(crate) claimed_at: UtcInstant,
}

pub(crate) async fn dispatch_place<C: Clock + ?Sized>(
    transport: &SaxoTransport,
    wire: PlaceWire<'_>,
    clock: &C,
    deadline: Deadline,
) -> (SaxoOrderDispatchOutcome, AttemptOutcome) {
    let ts = clock.now().unwrap_or(wire.claimed_at);
    match transport
        .write_json(
            Method::POST,
            "/trade/v2/orders",
            Some(wire.body),
            clock,
            deadline,
        )
        .await
    {
        Ok(Ok(reply)) => handle_place_ok(reply.body.as_ref(), wire.req, wire.ext_ref, wire.qty, ts),
        Ok(Err(failure)) => map_write_failure(failure, ts),
        Err(_) => unknown_order_outcome("saxo_write_blocked", ts),
    }
}

fn handle_place_ok(
    body: Option<&Value>,
    req: &SaxoNewOrderRequest,
    ext_ref: &str,
    qty: &Qty,
    ts: UtcInstant,
) -> (SaxoOrderDispatchOutcome, AttemptOutcome) {
    let Some(oid) = extract_str_order_id(body) else {
        return unknown_order_outcome("saxo_accepted_missing_order_id", ts);
    };
    let echoed = body
        .and_then(Value::as_object)
        .and_then(|o| o.get("ExternalReference"))
        .and_then(Value::as_str);
    if echoed.is_some_and(|e| e != ext_ref) {
        let reason = "saxo_external_reference_echo_mismatch".to_owned();
        return (
            SaxoOrderDispatchOutcome::Unknown {
                observed_order_id: Some(oid),
                reason: reason.clone(),
            },
            AttemptOutcome::Unknown {
                reason,
                observed_at: ts,
            },
        );
    }
    let dec_qty = Decimal::from(req.quantity);
    let snap = SaxoOrderSnapshot {
        order_id: oid.clone(),
        symbol: req.symbol.clone(),
        market: Some(req.market),
        side: Some(req.side),
        order_type: Some(req.order_type),
        quantity: dec_qty,
        price: req.price,
        filled: Decimal::ZERO,
        remaining: dec_qty,
        fill_price: None,
        status: SaxoOrderStatus::Accepted,
        external_reference: Some(ext_ref.to_owned()),
    };
    (
        SaxoOrderDispatchOutcome::Accepted { snapshot: snap },
        AttemptOutcome::Accepted {
            vendor_id: oid,
            accepted_qty: qty.clone(),
            observed_at: ts,
        },
    )
}

#[derive(Clone, Copy)]
pub(crate) struct AmendQtys<'a> {
    pub(crate) filled: Decimal,
    pub(crate) total: Decimal,
    pub(crate) qty: &'a Qty,
}

pub(crate) async fn dispatch_amend<C: Clock + ?Sized>(
    transport: &SaxoTransport,
    req: &SaxoAmendOrderRequest,
    qtys: AmendQtys<'_>,
    body: Vec<u8>,
    claimed_at: UtcInstant,
    clock: &C,
    deadline: Deadline,
) -> (SaxoOrderDispatchOutcome, AttemptOutcome) {
    let ts = clock.now().unwrap_or(claimed_at);
    match transport
        .write_json(
            Method::PATCH,
            "/trade/v2/orders",
            Some(body),
            clock,
            deadline,
        )
        .await
    {
        Ok(Ok(reply)) => {
            let Some(oid) = extract_str_order_id(reply.body.as_ref()) else {
                return unknown_order_outcome("saxo_amend_missing_order_id", ts);
            };
            let snap = SaxoOrderSnapshot {
                order_id: oid.clone(),
                symbol: req.symbol.clone(),
                market: Some(req.market),
                side: Some(req.side),
                order_type: Some(req.order_type),
                quantity: qtys.total,
                price: req.price,
                filled: qtys.filled,
                remaining: Decimal::from(req.new_remaining_qty),
                fill_price: None,
                status: SaxoOrderStatus::Accepted,
                external_reference: None,
            };
            (
                SaxoOrderDispatchOutcome::Accepted { snapshot: snap },
                AttemptOutcome::Accepted {
                    vendor_id: oid,
                    accepted_qty: qtys.qty.clone(),
                    observed_at: ts,
                },
            )
        }
        Ok(Err(failure)) => map_write_failure(failure, ts),
        Err(_) => unknown_order_outcome("saxo_amend_blocked", ts),
    }
}

fn extract_str_order_id(body: Option<&Value>) -> Option<String> {
    body.and_then(Value::as_object)
        .and_then(|o| o.get("OrderId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn unknown_order_outcome(
    reason: &str,
    ts: UtcInstant,
) -> (SaxoOrderDispatchOutcome, AttemptOutcome) {
    let owned = reason.to_owned();
    (
        SaxoOrderDispatchOutcome::Unknown {
            observed_order_id: None,
            reason: owned.clone(),
        },
        AttemptOutcome::Unknown {
            reason: owned,
            observed_at: ts,
        },
    )
}

fn map_write_failure(
    failure: SaxoWriteFailure,
    ts: UtcInstant,
) -> (SaxoOrderDispatchOutcome, AttemptOutcome) {
    match &failure {
        SaxoWriteFailure::Definitive { kind, code, .. } => (
            SaxoOrderDispatchOutcome::Rejected {
                failure: failure.clone(),
            },
            attempt_for_reject(*kind, code, ts),
        ),
        SaxoWriteFailure::Unknown {
            observed_order_id,
            reason,
            ..
        } => (
            SaxoOrderDispatchOutcome::Unknown {
                observed_order_id: observed_order_id.clone(),
                reason: reason.clone(),
            },
            AttemptOutcome::Unknown {
                reason: reason.clone(),
                observed_at: ts,
            },
        ),
    }
}

pub(crate) fn attempt_for_reject(
    kind: SaxoRejectKind,
    code: &str,
    ts: UtcInstant,
) -> AttemptOutcome {
    let reason = format!("saxo_{code}");
    match kind {
        SaxoRejectKind::Rejected => AttemptOutcome::Rejected {
            reason,
            observed_at: ts,
        },
        SaxoRejectKind::TokenExpired | SaxoRejectKind::RateLimited => AttemptOutcome::NotSent {
            reason,
            observed_at: ts,
        },
    }
}
