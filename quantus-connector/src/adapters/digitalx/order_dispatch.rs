//! Single-dispatch wire helpers and ledger verification for [`crate::DigitalXOrderClient`].
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed, Qty,
};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    adapters::digitalx::{
        errors::{DigitalXErrorKind, DigitalXWireError},
        http::DigitalXTransport,
        order::{
            invalid_req, DigitalXCancelOrderRequest, DigitalXCancelOutcome,
            DigitalXNewOrderRequest, DigitalXOrderDispatchOutcome, DigitalXOrderError,
            ValidatedDigitalXOrder,
        },
        parse::parse_id_string,
        read::fetch_digitalx_order,
        types::{DigitalXOrderLookup, DigitalXOrderSnapshot, DigitalXOrderStatus},
    },
    core::Mode,
    order::{
        AttemptOutcome, ClaimDecision, ClaimRequest, LedgerRecord, LedgerState, OrderLedgerPort,
        OrderSide, PayloadFingerprint,
    },
    reconcile::ReconcileStatus,
};

pub(crate) enum ClaimSlot {
    Claimed(u64),
    Existing(Box<LedgerRecord>),
}

pub(crate) async fn claim_ledger<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    claim: &ClaimRequest,
    fingerprint: &PayloadFingerprint,
) -> Result<ClaimSlot, DigitalXOrderError> {
    match ledger.claim_sending(claim).await {
        Ok(ClaimDecision::Claimed { attempt_id }) => Ok(ClaimSlot::Claimed(attempt_id)),
        Ok(ClaimDecision::AlreadyClaimed(rec)) => Ok(ClaimSlot::Existing(rec)),
        Ok(ClaimDecision::Conflict {
            existing_fingerprint,
        }) => Err(DigitalXOrderError::Conflict {
            existing: existing_fingerprint,
            requested: fingerprint.clone(),
        }),
        Ok(ClaimDecision::GenerationMismatch { expected, actual }) => {
            Err(DigitalXOrderError::GenerationMismatch { expected, actual })
        }
        Err(err) => Err(DigitalXOrderError::LedgerUnavailable { reason: err.reason }),
    }
}

pub(crate) async fn verify_original_order<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    account_id: &str,
    request: &DigitalXCancelOrderRequest,
) -> Result<(), DigitalXOrderError> {
    let orig = match ledger.load_record(&request.original_intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => return Err(invalid_req("digitalx_cancel_original_not_in_ledger")),
        Err(err) => return Err(DigitalXOrderError::LedgerUnavailable { reason: err.reason }),
    };
    if orig.intent_key.account_id != account_id || orig.intent_key.instrument_id != request.symbol {
        return Err(invalid_req("digitalx_cancel_scope_mismatch"));
    }
    if orig
        .reconciled
        .as_ref()
        .is_some_and(|s| s.status == ReconcileStatus::Closed)
    {
        return Err(invalid_req("digitalx_cancel_order_already_closed"));
    }
    let known_id = orig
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
    match known_id {
        Some(vid) if vid == request.order_id => Ok(()),
        Some(_) => Err(invalid_req("digitalx_cancel_order_id_mismatch")),
        None => Err(invalid_req("digitalx_cancel_original_unconfirmed")),
    }
}

pub(crate) struct PostDispatchCtx<'a> {
    pub(crate) mode: Mode,
    pub(crate) request: &'a DigitalXNewOrderRequest,
    pub(crate) validated: &'a ValidatedDigitalXOrder,
    pub(crate) req_qty: &'a Qty,
    pub(crate) claimed_at: UtcInstant,
}

pub(crate) struct DeleteDispatchCtx<'a> {
    pub(crate) mode: Mode,
    pub(crate) symbol: &'a str,
    pub(crate) native: &'a str,
    pub(crate) order_id: &'a str,
    pub(crate) zero_qty: &'a Qty,
    pub(crate) claimed_at: UtcInstant,
}

pub(crate) async fn dispatch_post<C: Clock + ?Sized>(
    transport: &DigitalXTransport,
    ctx: &PostDispatchCtx<'_>,
    clock: &C,
    deadline: Deadline,
) -> (DigitalXOrderDispatchOutcome, AttemptOutcome) {
    let request = ctx.request;
    let v = ctx.validated;
    let side_s = match request.side {
        OrderSide::Buy => "buy",
        OrderSide::Sell => "sell",
    };
    let best_s = request.best_nth.map(|n| n.to_string());
    let pp_pct_s = request.price_protection_percent.map(|n| n.to_string());
    let mut params = vec![
        ("symbol", v.native_symbol.as_str()),
        ("side", side_s),
        ("orderType", request.order_type.as_wire_str()),
        ("timeInForce", v.tif.as_wire_str()),
        (
            if v.quote_buy { "amt" } else { "qty" },
            v.amount_wire.as_str(),
        ),
    ];
    if let Some(ref px) = v.price_wire {
        params.push(("price", px.as_str()));
    }
    if let Some(ref bn) = best_s {
        params.push(("bestNth", bn.as_str()));
    }
    if let Some(stp) = request.stp {
        params.push(("stp", stp.as_wire_str()));
    }
    if let Some(pp) = request.price_protection {
        params.push(("pp", if pp { "true" } else { "false" }));
    }
    if let Some(ref pct) = pp_pct_s {
        params.push(("ppPercent", pct.as_str()));
    }
    params.push(("clientOrderId", v.client_order_id.as_str()));
    match transport
        .signed_post_form(ctx.mode, "/v2/orders", &params, clock, deadline)
        .await
    {
        Ok(Ok((data, observed))) => match_post_ok(&data, observed, request, v, ctx.req_qty),
        Ok(Err(wire)) => classify_post_err(wire, clock.now().unwrap_or(ctx.claimed_at)),
        Err(_) => unknown_post(
            "digitalx_post_dispatch_unknown",
            clock.now().unwrap_or(ctx.claimed_at),
        ),
    }
}

pub(crate) async fn dispatch_delete<C: Clock + ?Sized>(
    transport: &DigitalXTransport,
    ctx: &DeleteDispatchCtx<'_>,
    clock: &C,
    deadline: Deadline,
) -> (DigitalXCancelOutcome, AttemptOutcome) {
    match transport
        .signed_delete(
            ctx.mode,
            "/v2/orders",
            &[("symbol", ctx.native), ("orderId", ctx.order_id)],
            clock,
            deadline,
        )
        .await
    {
        Ok(Ok((_, observed))) => followup_cancel(transport, ctx, observed, clock, deadline).await,
        Ok(Err(wire)) => classify_delete_err(wire, clock.now().unwrap_or(ctx.claimed_at)),
        Err(_) => {
            let reason = "digitalx_cancel_dispatch_unknown".to_owned();
            let ts = clock.now().unwrap_or(ctx.claimed_at);
            (
                DigitalXCancelOutcome::Unknown {
                    reason: reason.clone(),
                    wire: None,
                },
                AttemptOutcome::Unknown {
                    reason,
                    observed_at: ts,
                },
            )
        }
    }
}

async fn followup_cancel<C: Clock + ?Sized>(
    transport: &DigitalXTransport,
    ctx: &DeleteDispatchCtx<'_>,
    observed: UtcInstant,
    clock: &C,
    deadline: Deadline,
) -> (DigitalXCancelOutcome, AttemptOutcome) {
    let lookup = DigitalXOrderLookup::OrderId(ctx.order_id.to_owned());
    match fetch_digitalx_order(transport, ctx.mode, ctx.symbol, &lookup, clock, deadline).await {
        Ok(Observed::Known(snap)) if snap.status.is_terminal() => (
            DigitalXCancelOutcome::Resolved { snapshot: snap },
            AttemptOutcome::Accepted {
                vendor_id: ctx.order_id.to_owned(),
                accepted_qty: ctx.zero_qty.clone(),
                observed_at: observed,
            },
        ),
        Ok(Observed::Known(snap)) => pending_cancel(
            ctx.order_id,
            Some(snap),
            "digitalx_cancel_ack_still_open",
            observed,
        ),
        Ok(Observed::Unknown { reason }) => pending_cancel(ctx.order_id, None, &reason, observed),
        Err(_) => pending_cancel(
            ctx.order_id,
            None,
            "digitalx_cancel_followup_failed",
            observed,
        ),
    }
}

fn pending_cancel(
    order_id: &str,
    latest: Option<DigitalXOrderSnapshot>,
    reason: &str,
    observed: UtcInstant,
) -> (DigitalXCancelOutcome, AttemptOutcome) {
    let owned = reason.to_owned();
    (
        DigitalXCancelOutcome::AckPendingReconcile {
            order_id: order_id.to_owned(),
            latest,
            reason: owned.clone(),
        },
        AttemptOutcome::Unknown {
            reason: owned,
            observed_at: observed,
        },
    )
}

fn match_post_ok(
    data: &Value,
    observed: UtcInstant,
    request: &DigitalXNewOrderRequest,
    v: &ValidatedDigitalXOrder,
    req_qty: &Qty,
) -> (DigitalXOrderDispatchOutcome, AttemptOutcome) {
    let Some(oid) = data
        .as_object()
        .and_then(|o| parse_id_string(o.get("orderId")))
    else {
        return unknown_post("digitalx_missing_order_id_reconcile", observed);
    };
    if data
        .get("clientOrderId")
        .and_then(Value::as_str)
        .is_some_and(|echoed| !echoed.is_empty() && echoed != v.client_order_id)
    {
        return unknown_post("digitalx_client_order_id_mismatch_reconcile", observed);
    }
    let snap = DigitalXOrderSnapshot {
        order_id: oid.clone(),
        client_order_id: Some(v.client_order_id.clone()),
        symbol: request.symbol.clone(),
        side: Some(request.side),
        order_type: Some(request.order_type),
        amount_base: if v.quote_buy {
            None
        } else {
            Some(request.amount)
        },
        amount_quote: if v.quote_buy {
            Some(request.amount)
        } else {
            None
        },
        cost_quote: None,
        price: request.price,
        filled_base: Decimal::ZERO,
        remaining_base: if v.quote_buy {
            None
        } else {
            Some(request.amount)
        },
        status: DigitalXOrderStatus::Pending,
        raw_status: "pending".to_owned(),
        created_at_ms: 0,
    };
    (
        DigitalXOrderDispatchOutcome::AcceptedPending {
            order_id: oid.clone(),
            client_order_id: v.client_order_id.clone(),
            snapshot: snap,
        },
        AttemptOutcome::Accepted {
            vendor_id: oid,
            accepted_qty: req_qty.clone(),
            observed_at: observed,
        },
    )
}

fn unknown_post(reason: &str, ts: UtcInstant) -> (DigitalXOrderDispatchOutcome, AttemptOutcome) {
    let owned = reason.to_owned();
    (
        DigitalXOrderDispatchOutcome::Unknown {
            reason: owned.clone(),
            wire: None,
        },
        AttemptOutcome::Unknown {
            reason: owned,
            observed_at: ts,
        },
    )
}

fn classify_post_err(
    wire: DigitalXWireError,
    ts: UtcInstant,
) -> (DigitalXOrderDispatchOutcome, AttemptOutcome) {
    let reason = wire.reason.clone();
    match wire.kind {
        DigitalXErrorKind::InvalidOrder | DigitalXErrorKind::InsufficientBalance => (
            DigitalXOrderDispatchOutcome::Rejected { wire },
            AttemptOutcome::Rejected {
                reason,
                observed_at: ts,
            },
        ),
        DigitalXErrorKind::Authentication | DigitalXErrorKind::RateLimited => (
            DigitalXOrderDispatchOutcome::NotSent { wire },
            AttemptOutcome::NotSent {
                reason,
                observed_at: ts,
            },
        ),
        DigitalXErrorKind::DuplicateOrder
        | DigitalXErrorKind::OrderNotFound
        | DigitalXErrorKind::Unknown => (
            DigitalXOrderDispatchOutcome::Unknown {
                reason: reason.clone(),
                wire: Some(wire),
            },
            AttemptOutcome::Unknown {
                reason,
                observed_at: ts,
            },
        ),
    }
}

fn classify_delete_err(
    wire: DigitalXWireError,
    ts: UtcInstant,
) -> (DigitalXCancelOutcome, AttemptOutcome) {
    let reason = wire.reason.clone();
    match wire.kind {
        DigitalXErrorKind::OrderNotFound => (
            DigitalXCancelOutcome::NotFound { wire },
            AttemptOutcome::Rejected {
                reason,
                observed_at: ts,
            },
        ),
        DigitalXErrorKind::InvalidOrder | DigitalXErrorKind::InsufficientBalance => (
            DigitalXCancelOutcome::Rejected { wire },
            AttemptOutcome::Rejected {
                reason,
                observed_at: ts,
            },
        ),
        DigitalXErrorKind::Authentication | DigitalXErrorKind::RateLimited => (
            DigitalXCancelOutcome::NotSent { wire },
            AttemptOutcome::NotSent {
                reason,
                observed_at: ts,
            },
        ),
        DigitalXErrorKind::DuplicateOrder | DigitalXErrorKind::Unknown => (
            DigitalXCancelOutcome::Unknown {
                reason: reason.clone(),
                wire: Some(wire),
            },
            AttemptOutcome::Unknown {
                reason,
                observed_at: ts,
            },
        ),
    }
}
