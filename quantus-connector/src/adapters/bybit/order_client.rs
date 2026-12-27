//! Guarded Bybit V5 order and cancel client enforcing double-evidence policy/approval + ledger claim.
use std::fmt;

use qb_types::time::{Clock, Deadline};

use crate::{
    adapters::bybit::{
        http::BybitTransport,
        order::{
            BybitCancelOrderRequest, BybitCancelOutcome, BybitCancelSubmitOutcome,
            BybitNewOrderRequest, BybitOrderDispatchOutcome, BybitOrderError,
            BybitOrderSubmitOutcome,
        },
        order_fingerprint::{
            bybit_cancel_fingerprint, bybit_order_fingerprint, map_connector_error, map_gate_error,
            resolve_order_link_id, validate_and_compute_order_notional, zero_bybit_cancel_notional,
        },
        order_gate::{
            authorize_bybit_write, validate_bybit_guard_identity, validate_bybit_write_scope,
            verify_bybit_token_binding, BybitDispatchGrant, BybitWriteGuard,
        },
        order_ledger::{
            claim_bybit_intent, finish_cancel_dispatch, finish_order_dispatch,
            verify_original_order_in_ledger, BybitClaimSlot, BybitDispatchRecordCtx,
        },
        order_wire::{
            parse_cancel_order_response, parse_create_order_response,
            serialize_and_verify_cancel_order, serialize_and_verify_new_order,
            verify_cancel_order_wire, verify_new_order_wire, PreparedCancelWire,
            PreparedNewOrderWire, BYBIT_CANCEL_ORDER_PATH, BYBIT_CREATE_ORDER_PATH,
        },
        types::{is_valid_order_link_id, parse_bybit_symbol},
        BybitConfig,
    },
    core::{is_safe_identifier, Scope},
    order::OrderLedgerPort,
};

/// Guarded Bybit V5 single-POST order/cancel client separated from `Broker<ReadOnly>`.
///
/// [`BybitOrderClient::submit_order`] cannot be called without a [`BybitWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{BybitNewOrderRequest, BybitOrderClient, Scope};
/// async fn unguarded_bybit_submit(
///     client: &BybitOrderClient,
///     scope: &Scope,
///     req: &BybitNewOrderRequest,
///     clock: &FixedClock,
///     deadline: Deadline,
/// ) {
///     let _ = client.submit_order(scope, req, clock, deadline).await;
/// }
/// ```
///
/// [`BybitOrderClient::cancel_order`] cannot be called without a [`BybitWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{BybitCancelOrderRequest, BybitOrderClient, Scope};
/// async fn unguarded_bybit_cancel(
///     client: &BybitOrderClient,
///     scope: &Scope,
///     req: &BybitCancelOrderRequest,
///     clock: &FixedClock,
///     deadline: Deadline,
/// ) {
///     let _ = client.cancel_order(scope, req, clock, deadline).await;
/// }
/// ```
///
/// Crate-private dispatch helpers cannot be called outside `quantus-connector`:
///
/// ```compile_fail,E0624
/// use qb_types::time::FixedClock;
/// use quantus_connector::BybitOrderClient;
/// fn bypass_private_bybit_dispatch() {
///     let _ = BybitOrderClient::dispatch_new_order_wire::<FixedClock>;
/// }
/// ```
pub struct BybitOrderClient {
    transport: BybitTransport,
}

impl fmt::Debug for BybitOrderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BybitOrderClient")
            .field("origin", &self.transport.origin)
            .field("max_pages", &self.transport.max_pages)
            .finish()
    }
}

impl BybitOrderClient {
    /// Builds a Bybit V5 order client targeting a validated HTTP origin.
    pub fn new(config: BybitConfig) -> Result<Self, BybitOrderError> {
        let transport = BybitTransport::new(config).map_err(map_connector_error)?;
        Ok(Self { transport })
    }

    /// Submits a single Bybit V5 order through the mandatory double-evidence policy/approval +
    /// atomic `OrderLedgerPort` claim gate and dispatches at most one `NoRetry` POST.
    pub async fn submit_order<L, C>(
        &self,
        guard: &BybitWriteGuard<'_>,
        request: &BybitNewOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BybitOrderSubmitOutcome, BybitOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        validate_bybit_write_scope(guard.scope)?;
        let parsed = parse_bybit_symbol(guard.scope.product, &request.symbol)
            .map_err(map_connector_error)?;
        validate_bybit_guard_identity(guard, &parsed.canonical, Some(request.side))?;
        let effective_link_id =
            resolve_order_link_id(guard.intent_key, request.order_link_id.as_deref())?;
        let notional = validate_and_compute_order_notional(guard.scope, &parsed, request)?;
        let fingerprint = bybit_order_fingerprint(guard.scope, request)?;
        let now = clock.now().map_err(|_| BybitOrderError::ClockFailure)?;
        let grant = authorize_bybit_write(guard, &notional, &fingerprint, now)?;
        let prepared =
            serialize_and_verify_new_order(guard.scope, &parsed, request, &effective_link_id)?;

        let attempt_id = match claim_bybit_intent(
            ledger,
            guard,
            &fingerprint,
            &effective_link_id,
            &notional,
            now,
        )
        .await?
        {
            BybitClaimSlot::Acquired(id) => id,
            BybitClaimSlot::Existing(record) => {
                return Ok(BybitOrderSubmitOutcome::AlreadyRecorded { record });
            }
        };

        let dispatch = self
            .dispatch_new_order_wire(grant, guard.scope, prepared, clock, deadline)
            .await;
        let ctx = BybitDispatchRecordCtx {
            intent_key: guard.intent_key,
            attempt_id,
            client_order_id: effective_link_id,
            requested_qty: &notional.requested_qty,
            claimed_at: now,
        };
        Ok(finish_order_dispatch(ledger, ctx, dispatch, clock).await)
    }

    /// Cancels a single ledger-verified Bybit V5 order through the double-evidence gate.
    ///
    /// Exchange cancel ACK returns [`BybitCancelOutcome::CancelPendingReconcile`] and records
    /// `Unknown` in the ledger; only read-only reconciliation proves final cancellation.
    pub async fn cancel_order<L, C>(
        &self,
        guard: &BybitWriteGuard<'_>,
        request: &BybitCancelOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BybitCancelSubmitOutcome, BybitOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        validate_bybit_write_scope(guard.scope)?;
        let parsed = parse_bybit_symbol(guard.scope.product, &request.symbol)
            .map_err(map_connector_error)?;
        validate_bybit_guard_identity(guard, &parsed.canonical, None)?;
        validate_cancel_request_basics(guard, request, &parsed.canonical)?;
        let fingerprint = bybit_cancel_fingerprint(guard.scope, request)?;
        let notional = zero_bybit_cancel_notional(guard.policy)?;
        let now = clock.now().map_err(|_| BybitOrderError::ClockFailure)?;
        let grant = authorize_bybit_write(guard, &notional, &fingerprint, now)?;
        verify_original_order_in_ledger(ledger, guard.scope, request, &parsed.canonical).await?;
        let prepared = serialize_and_verify_cancel_order(guard.scope, &parsed, request)?;
        let cancel_client_id = guard.intent_key.client_order_id();

        let attempt_id = match claim_bybit_intent(
            ledger,
            guard,
            &fingerprint,
            &cancel_client_id,
            &notional,
            now,
        )
        .await?
        {
            BybitClaimSlot::Acquired(id) => id,
            BybitClaimSlot::Existing(record) => {
                return Ok(BybitCancelSubmitOutcome::AlreadyRecorded { record });
            }
        };

        let dispatch = self
            .dispatch_cancel_order_wire(grant, guard.scope, prepared, clock, deadline)
            .await;
        let ctx = BybitDispatchRecordCtx {
            intent_key: guard.intent_key,
            attempt_id,
            client_order_id: cancel_client_id,
            requested_qty: &notional.requested_qty,
            claimed_at: now,
        };
        Ok(finish_cancel_dispatch(ledger, ctx, dispatch, clock).await)
    }

    pub(crate) async fn dispatch_new_order_wire<C: Clock + ?Sized>(
        &self,
        grant: BybitDispatchGrant,
        scope: &Scope,
        prepared: PreparedNewOrderWire,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BybitOrderDispatchOutcome, BybitOrderError> {
        validate_bybit_write_scope(scope)?;
        verify_bybit_token_binding(&grant.permit, &grant.intent, scope)?;
        verify_new_order_wire(&prepared)?;
        let expected_link = prepared.expected_order_link_id;
        match self
            .transport
            .signed_post_raw(
                scope.mode,
                BYBIT_CREATE_ORDER_PATH,
                prepared.raw_json,
                clock,
                deadline,
            )
            .await
            .map_err(map_connector_error)?
        {
            Ok(resp) => Ok(parse_create_order_response(
                resp.status,
                &resp.body,
                &expected_link,
            )),
            Err(wire_err) => Ok(BybitOrderDispatchOutcome::Unknown {
                reason: wire_err.reason,
            }),
        }
    }

    async fn dispatch_cancel_order_wire<C: Clock + ?Sized>(
        &self,
        grant: BybitDispatchGrant,
        scope: &Scope,
        prepared: PreparedCancelWire,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BybitCancelOutcome, BybitOrderError> {
        validate_bybit_write_scope(scope)?;
        verify_bybit_token_binding(&grant.permit, &grant.intent, scope)?;
        verify_cancel_order_wire(&prepared)?;
        let expected_id = prepared.expected_order_id;
        match self
            .transport
            .signed_post_raw(
                scope.mode,
                BYBIT_CANCEL_ORDER_PATH,
                prepared.raw_json,
                clock,
                deadline,
            )
            .await
            .map_err(map_connector_error)?
        {
            Ok(resp) => Ok(parse_cancel_order_response(
                resp.status,
                &resp.body,
                &expected_id,
            )),
            Err(wire_err) => Ok(BybitCancelOutcome::Unknown {
                reason: wire_err.reason,
            }),
        }
    }
}

fn validate_cancel_request_basics(
    guard: &BybitWriteGuard<'_>,
    request: &BybitCancelOrderRequest,
    canonical_symbol: &str,
) -> Result<(), BybitOrderError> {
    request
        .original_intent_key
        .validate()
        .map_err(map_gate_error)?;
    if &request.original_intent_key == guard.intent_key {
        return Err(BybitOrderError::pre_send_rejected(
            "bybit_cancel_requires_distinct_intent_key",
        ));
    }
    if request.original_intent_key.account_id != guard.scope.account_ref {
        return Err(BybitOrderError::pre_send_rejected(
            "bybit_cancel_account_mismatch",
        ));
    }
    if request.original_intent_key.instrument_id != canonical_symbol {
        return Err(BybitOrderError::pre_send_rejected(
            "bybit_cancel_symbol_mismatch",
        ));
    }
    if !is_safe_identifier(&request.order_id) {
        return Err(BybitOrderError::pre_send_rejected("invalid_bybit_order_id"));
    }
    if let Some(link_id) = &request.order_link_id {
        if !is_valid_order_link_id(link_id) {
            return Err(BybitOrderError::pre_send_rejected(
                "invalid_bybit_order_link_id",
            ));
        }
    }
    Ok(())
}
