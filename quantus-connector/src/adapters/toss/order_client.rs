//! Guarded Toss Securities order/cancel client enforcing double-evidence policy/approval + ledger claim.
use std::fmt;

use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::toss::{
        env::{reject_toss_prod_env, validate_toss_symbol},
        http::TossTransport,
        order::{
            TossCancelOrderRequest, TossCancelOutcome, TossCancelSubmitOutcome,
            TossNewOrderRequest, TossOrderDispatchOutcome, TossOrderError, TossOrderSubmitOutcome,
        },
        order_fingerprint::{map_connector_error, toss_cancel_fingerprint, toss_order_fingerprint},
        order_gate::{
            authorize_toss_write, validate_toss_guard_identity, validate_toss_write_scope,
            verify_toss_token_binding, TossDispatchGrant, TossWriteGuard,
        },
        order_ledger::{
            claim_toss_intent, finish_toss_cancel_dispatch, finish_toss_order_dispatch,
            verify_original_order_in_ledger, TossClaimSlot, TossDispatchRecordCtx,
        },
        order_validate::{
            check_existing_cancel_intent, validate_and_compute_toss_notional,
            validate_cancel_request_basics, verify_full_remaining_quantity,
            zero_toss_cancel_notional,
        },
        order_wire::{
            parse_toss_cancel_order_response, parse_toss_create_order_response,
            serialize_and_verify_toss_new_order, toss_cancel_order_path,
            verify_toss_new_order_wire, PreparedTossOrderWire, TOSS_CREATE_ORDER_PATH,
        },
        read::fetch_toss_open_orders,
        TossConfig,
    },
    core::Scope,
    order::OrderLedgerPort,
};

/// Guarded Toss Securities single-POST order/cancel client separated from `Broker<ReadOnly>`.
///
/// [`TossOrderClient::submit_order`] cannot be called without a [`TossWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{Scope, TossNewOrderRequest, TossOrderClient};
/// async fn unguarded_toss_submit(
///     client: &TossOrderClient,
///     scope: &Scope,
///     req: &TossNewOrderRequest,
///     clock: &FixedClock,
///     deadline: Deadline,
/// ) {
///     let _ = client.submit_order(scope, req, clock, deadline).await;
/// }
/// ```
///
/// [`TossOrderClient::cancel_order`] cannot be called without a [`TossWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{Scope, TossCancelOrderRequest, TossOrderClient};
/// async fn unguarded_toss_cancel(
///     client: &TossOrderClient,
///     scope: &Scope,
///     req: &TossCancelOrderRequest,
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
/// use quantus_connector::TossOrderClient;
/// fn bypass_private_toss_dispatch() {
///     let _ = TossOrderClient::dispatch_new_order_wire;
/// }
/// ```
pub struct TossOrderClient {
    transport: TossTransport,
}

impl fmt::Debug for TossOrderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TossOrderClient")
            .field("env", &self.transport.env)
            .field("origin", &self.transport.origin)
            .field("account_seq", &self.transport.account_seq)
            .field("allow_us_pilot", &self.transport.allow_us_pilot)
            .field("allow_us_fractional", &self.transport.allow_us_fractional)
            .field("dry_run", &self.transport.dry_run)
            .finish()
    }
}

impl TossOrderClient {
    /// Builds a Toss order client; unconditionally rejects `TossEnv::Prod` and `account_seq == 0`.
    pub fn new(config: TossConfig) -> Result<Self, TossOrderError> {
        // Layer 4: block TossEnv::Prod at TossOrderClient::new before constructing transport.
        reject_toss_prod_env(config.env)
            .map_err(|_| TossOrderError::invalid_config("toss_live_mode_forbidden"))?;
        let transport = TossTransport::new(config).map_err(map_connector_error)?;
        Ok(Self { transport })
    }

    /// Submits a single Toss order through the double-evidence policy/approval + atomic
    /// `OrderLedgerPort` claim gate and transmits at most one `NoRetry` POST.
    pub async fn submit_order<L, C>(
        &self,
        guard: &TossWriteGuard<'_>,
        request: &TossNewOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<TossOrderSubmitOutcome, TossOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        validate_toss_write_scope(
            guard.scope,
            self.transport.env,
            self.transport.allow_us_pilot,
            self.transport.allow_us_fractional,
            self.transport.dry_run,
            request.kind.is_fractional(),
        )?;
        let valid_symbol = validate_toss_symbol(guard.scope.market, &request.symbol)
            .map_err(map_connector_error)?;
        validate_toss_guard_identity(guard, &valid_symbol, Some(request.side))?;
        let now = clock.now().map_err(|_| TossOrderError::ClockFailure)?;
        let notional = validate_and_compute_toss_notional(guard.scope, request, now)?;
        let fingerprint = toss_order_fingerprint(guard.scope, request)?;
        let grant = authorize_toss_write(guard, &notional, &fingerprint, now)?;
        let client_order_id = guard.intent_key.client_order_id();
        let prepared = serialize_and_verify_toss_new_order(request, &client_order_id)?;

        let attempt_id = match claim_toss_intent(
            ledger,
            guard,
            &fingerprint,
            &client_order_id,
            &notional,
            now,
        )
        .await?
        {
            TossClaimSlot::Acquired(id) => id,
            TossClaimSlot::Existing(record) => {
                return Ok(TossOrderSubmitOutcome::AlreadyRecorded { record });
            }
        };
        let dispatch = self
            .dispatch_new_order_wire(grant, guard.scope, prepared, deadline)
            .await;
        let ctx = TossDispatchRecordCtx {
            intent_key: guard.intent_key,
            attempt_id,
            client_order_id,
            requested_qty: &notional.requested_qty,
            claimed_at: now,
        };
        Ok(finish_toss_order_dispatch(ledger, ctx, dispatch, clock).await)
    }

    /// Cancels a single ledger-verified Toss order after confirming `request.quantity` equals the
    /// exact remaining quantity from `list_open_orders` (partial cancels are refused pre-POST).
    ///
    /// A cancel ACK returns [`TossCancelOutcome::CancelPendingReconcile`] and records
    /// `LedgerState::Unknown` until read-only reconciliation confirms final cancellation.
    pub async fn cancel_order<L, C>(
        &self,
        guard: &TossWriteGuard<'_>,
        request: &TossCancelOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<TossCancelSubmitOutcome, TossOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        validate_toss_write_scope(
            guard.scope,
            self.transport.env,
            self.transport.allow_us_pilot,
            self.transport.allow_us_fractional,
            self.transport.dry_run,
            false,
        )?;
        let valid_symbol = validate_toss_symbol(guard.scope.market, &request.symbol)
            .map_err(map_connector_error)?;
        validate_toss_guard_identity(guard, &valid_symbol, None)?;
        validate_cancel_request_basics(guard, request, &valid_symbol)?;
        let fingerprint = toss_cancel_fingerprint(guard.scope, request)?;
        let notional = zero_toss_cancel_notional(guard.policy)?;
        let now = clock.now().map_err(|_| TossOrderError::ClockFailure)?;
        let grant = authorize_toss_write(guard, &notional, &fingerprint, now)?;
        verify_original_order_in_ledger(ledger, guard.scope, request).await?;
        if let Some(existing) =
            check_existing_cancel_intent(ledger, guard.intent_key, &fingerprint).await?
        {
            return Ok(TossCancelSubmitOutcome::AlreadyRecorded { record: existing });
        }
        let open_rows = match fetch_toss_open_orders(
            &self.transport,
            guard.scope,
            Some(&valid_symbol),
            clock,
            deadline,
        )
        .await
        .map_err(map_connector_error)?
        {
            Observed::Known(rows) => rows,
            Observed::Unknown { reason } => {
                return Err(TossOrderError::LedgerUnavailable { reason });
            }
        };
        verify_full_remaining_quantity(&open_rows, request)?;
        let cancel_path = toss_cancel_order_path(&request.order_id)?;
        let cancel_client_id = guard.intent_key.client_order_id();
        let attempt_id = match claim_toss_intent(
            ledger,
            guard,
            &fingerprint,
            &cancel_client_id,
            &notional,
            now,
        )
        .await?
        {
            TossClaimSlot::Acquired(id) => id,
            TossClaimSlot::Existing(record) => {
                return Ok(TossCancelSubmitOutcome::AlreadyRecorded { record });
            }
        };
        let dispatch = self
            .dispatch_cancel_order_wire(
                grant,
                guard.scope,
                &cancel_path,
                &request.order_id,
                deadline,
            )
            .await;
        let ctx = TossDispatchRecordCtx {
            intent_key: guard.intent_key,
            attempt_id,
            client_order_id: cancel_client_id,
            requested_qty: &notional.requested_qty,
            claimed_at: now,
        };
        Ok(finish_toss_cancel_dispatch(ledger, ctx, dispatch, clock).await)
    }

    pub(crate) async fn dispatch_new_order_wire(
        &self,
        grant: TossDispatchGrant,
        scope: &Scope,
        prepared: PreparedTossOrderWire,
        deadline: Deadline,
    ) -> Result<TossOrderDispatchOutcome, TossOrderError> {
        validate_toss_write_scope(
            scope,
            self.transport.env,
            self.transport.allow_us_pilot,
            self.transport.allow_us_fractional,
            self.transport.dry_run,
            false,
        )?;
        verify_toss_token_binding(&grant.permit, &grant.intent, scope)?;
        verify_toss_new_order_wire(&prepared)?;
        let expected_cid = prepared.expected_client_order_id;
        match self
            .transport
            .post_raw(
                scope.mode,
                TOSS_CREATE_ORDER_PATH,
                Some(prepared.raw_json),
                deadline,
            )
            .await
            .map_err(map_connector_error)?
        {
            Ok(resp) => Ok(parse_toss_create_order_response(
                resp.status,
                &resp.body,
                &expected_cid,
            )),
            Err(reason) => Ok(TossOrderDispatchOutcome::Unknown { reason }),
        }
    }

    async fn dispatch_cancel_order_wire(
        &self,
        grant: TossDispatchGrant,
        scope: &Scope,
        cancel_path: &str,
        original_order_id: &str,
        deadline: Deadline,
    ) -> Result<TossCancelOutcome, TossOrderError> {
        validate_toss_write_scope(
            scope,
            self.transport.env,
            self.transport.allow_us_pilot,
            self.transport.allow_us_fractional,
            self.transport.dry_run,
            false,
        )?;
        verify_toss_token_binding(&grant.permit, &grant.intent, scope)?;
        match self
            .transport
            .post_raw(scope.mode, cancel_path, None, deadline)
            .await
            .map_err(map_connector_error)?
        {
            Ok(resp) => Ok(parse_toss_cancel_order_response(
                resp.status,
                &resp.body,
                original_order_id,
            )),
            Err(reason) => Ok(TossCancelOutcome::Unknown { reason }),
        }
    }
}
