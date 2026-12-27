//! Guarded DBFI KR/US single-POST order & cancel client enforcing double evidence and safety locks.
use std::fmt;

use qb_types::time::{Clock, Deadline};
use rust_decimal::Decimal;

use crate::{
    adapters::dbfi::{
        env::{require_mock_env_and_host_for_write, validate_dbfi_write_scope},
        errors::DbfiOrderError,
        http::{DbfiPostError, DbfiTransport},
        order::{
            DbfiCancelDispatchOutcome, DbfiCancelOrderRequest, DbfiCancelSubmitOutcome,
            DbfiNewOrderRequest, DbfiOrderDispatchOutcome, DbfiOrderSubmitOutcome,
        },
        order_fingerprint::{dbfi_cancel_fingerprint, dbfi_order_fingerprint},
        order_gate::{
            authorize_dbfi_write, validate_dbfi_guard_identity, verify_grant_before_send,
            DbfiDispatchGrant, DbfiWriteGuard,
        },
        order_ledger::{
            check_existing_dbfi_intent, claim_dbfi_intent, record_cancel_outcome,
            record_order_outcome, verify_original_order_in_ledger, DbfiClaimSlot,
        },
        order_validate::{
            enforce_dbfi_write_locks, validate_cancel_inputs, validate_new_order_economics,
        },
        order_wire::{
            parse_cancel_wire_response, parse_new_order_wire_response,
            serialize_and_verify_cancel_order, serialize_and_verify_new_order,
            verify_cancel_order_wire, verify_new_order_wire, PreparedDbfiCancelWire,
            PreparedDbfiOrderWire,
        },
        types::DbfiConfig,
    },
    core::Scope,
    order::OrderLedgerPort,
};

/// Dedicated DBFI KR/US single-POST order & cancel client separated from `Broker<ReadOnly>`.
///
/// [`DbfiOrderClient::submit_order`] cannot be called without [`DbfiWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{DbfiNewOrderRequest, DbfiOrderClient, Scope};
/// async fn unguarded_dbfi_submit(
///     client: &DbfiOrderClient, scope: &Scope, req: &DbfiNewOrderRequest,
///     clock: &FixedClock, deadline: Deadline,
/// ) {
///     let _ = client.submit_order(scope, req, clock, deadline).await;
/// }
/// ```
///
/// [`DbfiOrderClient::cancel_order`] cannot be called without [`DbfiWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{DbfiCancelOrderRequest, DbfiOrderClient, Scope};
/// async fn unguarded_dbfi_cancel(
///     client: &DbfiOrderClient, scope: &Scope, req: &DbfiCancelOrderRequest,
///     clock: &FixedClock, deadline: Deadline,
/// ) {
///     let _ = client.cancel_order(scope, req, clock, deadline).await;
/// }
/// ```
///
/// Crate-private raw wire dispatch helpers cannot be called outside `quantus-connector`:
///
/// ```compile_fail,E0624
/// use qb_types::time::FixedClock;
/// use quantus_connector::DbfiOrderClient;
/// fn bypass_private_dbfi_order_wire() {
///     let _ = DbfiOrderClient::dispatch_new_order_wire::<FixedClock>;
/// }
/// ```
///
/// ```compile_fail,E0624
/// use qb_types::time::FixedClock;
/// use quantus_connector::DbfiOrderClient;
/// fn bypass_private_dbfi_cancel_wire() {
///     let _ = DbfiOrderClient::dispatch_cancel_order_wire::<FixedClock>;
/// }
/// ```
pub struct DbfiOrderClient {
    transport: DbfiTransport,
}

impl fmt::Debug for DbfiOrderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DbfiOrderClient")
            .field("transport", &self.transport)
            .finish()
    }
}

impl DbfiOrderClient {
    /// Layer 4 construction guard: blocks `DbfiEnv::Prod`, prod DBFI hosts, and unallowlisted hosts.
    pub fn new(config: DbfiConfig) -> Result<Self, DbfiOrderError> {
        require_mock_env_and_host_for_write(config.env, &config.base_url)?;
        let transport = DbfiTransport::new(config)?;
        Ok(Self { transport })
    }

    /// Submits a single KR or US order through DBFI safety locks (`dry_run=false`,
    /// `demo_verified=true`, `allow_overseas`), double-evidence policy+approval guard,
    /// wire re-verification, and atomic `OrderLedgerPort::claim_sending` before at most 1 POST.
    pub async fn submit_order<L, C>(
        &self,
        guard: &DbfiWriteGuard<'_>,
        request: &DbfiNewOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<DbfiOrderSubmitOutcome, DbfiOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        enforce_dbfi_write_locks(&self.transport)?;
        validate_dbfi_write_scope(guard.scope, self.transport.allow_overseas)?;
        let econ = validate_new_order_economics(
            &self.transport,
            guard.scope,
            request,
            guard.market_reference_price,
        )?;
        validate_dbfi_guard_identity(guard, &econ.norm_symbol, Some(request.side))?;
        let now = clock.now().map_err(|_| DbfiOrderError::ClockFailure)?;
        let fingerprint = dbfi_order_fingerprint(
            guard.scope,
            guard.intent_key,
            request,
            guard.market_reference_price,
        )?;
        let grant = authorize_dbfi_write(guard, econ.notional, &econ.currency, &fingerprint, now)?;
        let prepared = serialize_and_verify_new_order(guard.scope.market, request, &econ)?;

        let client_order_id = guard.intent_key.client_order_id();
        let attempt_id = match claim_dbfi_intent(
            ledger,
            guard,
            &fingerprint,
            &client_order_id,
            &request.quantity,
            &econ.currency,
            now,
        )
        .await?
        {
            DbfiClaimSlot::Acquired(id) => id,
            DbfiClaimSlot::Existing(record) => {
                return Ok(DbfiOrderSubmitOutcome::AlreadyRecorded { record });
            }
        };

        let outcome = self
            .dispatch_new_order_wire(grant, guard.scope, request, prepared, clock, deadline)
            .await;
        Ok(record_order_outcome(
            ledger,
            guard.intent_key,
            attempt_id,
            client_order_id,
            outcome,
            now,
            clock,
        )
        .await)
    }

    /// Cancels a single ledger-verified KR (`/order-cancel`) or US (`/order` with `OrdTrdTpCode=2`)
    /// order through safety locks, double-evidence guard, original-order precheck, and atomic claim.
    pub async fn cancel_order<L, C>(
        &self,
        guard: &DbfiWriteGuard<'_>,
        request: &DbfiCancelOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<DbfiCancelSubmitOutcome, DbfiOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        enforce_dbfi_write_locks(&self.transport)?;
        validate_dbfi_write_scope(guard.scope, self.transport.allow_overseas)?;
        let validated = validate_cancel_inputs(&self.transport, guard, request)?;
        validate_dbfi_guard_identity(guard, &validated.norm_symbol, None)?;
        let now = clock.now().map_err(|_| DbfiOrderError::ClockFailure)?;
        let fingerprint = dbfi_cancel_fingerprint(guard.scope, guard.intent_key, request)?;
        let grant =
            authorize_dbfi_write(guard, Decimal::ZERO, &validated.currency, &fingerprint, now)?;

        if let Some(existing) =
            check_existing_dbfi_intent(ledger, guard.intent_key, &fingerprint).await?
        {
            return Ok(DbfiCancelSubmitOutcome::AlreadyRecorded { record: existing });
        }
        verify_original_order_in_ledger(ledger, guard.scope, request, &validated).await?;
        let prepared = serialize_and_verify_cancel_order(guard.scope.market, &validated)?;

        let client_order_id = guard.intent_key.client_order_id();
        let attempt_id = match claim_dbfi_intent(
            ledger,
            guard,
            &fingerprint,
            &client_order_id,
            &request.quantity,
            &validated.currency,
            now,
        )
        .await?
        {
            DbfiClaimSlot::Acquired(id) => id,
            DbfiClaimSlot::Existing(record) => {
                return Ok(DbfiCancelSubmitOutcome::AlreadyRecorded { record });
            }
        };

        let outcome = self
            .dispatch_cancel_order_wire(
                grant,
                guard.scope,
                &request.quantity,
                prepared,
                clock,
                deadline,
            )
            .await;
        Ok(record_cancel_outcome(
            ledger,
            guard.intent_key,
            attempt_id,
            client_order_id,
            outcome,
            now,
            clock,
        )
        .await)
    }

    pub(crate) async fn dispatch_new_order_wire<C: Clock + ?Sized>(
        &self,
        grant: DbfiDispatchGrant,
        scope: &Scope,
        request: &DbfiNewOrderRequest,
        prepared: PreparedDbfiOrderWire,
        clock: &C,
        deadline: Deadline,
    ) -> DbfiOrderDispatchOutcome {
        if let Err(err) = verify_grant_before_send(&grant, scope) {
            return DbfiOrderDispatchOutcome::NotSent {
                reason: err.to_string(),
            };
        }
        if let Err(err) = verify_new_order_wire(&prepared) {
            return DbfiOrderDispatchOutcome::NotSent {
                reason: err.to_string(),
            };
        }
        let resp = match self
            .transport
            .post_json(prepared.path, prepared.body, None, deadline)
            .await
        {
            Ok(resp) => resp,
            Err(DbfiPostError::PreSend(reason)) => {
                return DbfiOrderDispatchOutcome::NotSent { reason };
            }
            Err(DbfiPostError::Transport(reason)) => {
                return DbfiOrderDispatchOutcome::Unknown { reason };
            }
        };
        let Ok(observed_at) = clock.now() else {
            return DbfiOrderDispatchOutcome::Unknown {
                reason: "post_dispatch_clock_failure".to_owned(),
            };
        };
        parse_new_order_wire_response(
            resp.status,
            &resp.body,
            prepared.market,
            &prepared.expected_symbol,
            request,
            observed_at,
        )
    }

    pub(crate) async fn dispatch_cancel_order_wire<C: Clock + ?Sized>(
        &self,
        grant: DbfiDispatchGrant,
        scope: &Scope,
        quantity: &qb_types::Qty,
        prepared: PreparedDbfiCancelWire,
        clock: &C,
        deadline: Deadline,
    ) -> DbfiCancelDispatchOutcome {
        if let Err(err) = verify_grant_before_send(&grant, scope) {
            return DbfiCancelDispatchOutcome::NotSent {
                reason: err.to_string(),
            };
        }
        if let Err(err) = verify_cancel_order_wire(&prepared) {
            return DbfiCancelDispatchOutcome::NotSent {
                reason: err.to_string(),
            };
        }
        let resp = match self
            .transport
            .post_json(prepared.path, prepared.body, None, deadline)
            .await
        {
            Ok(resp) => resp,
            Err(DbfiPostError::PreSend(reason)) => {
                return DbfiCancelDispatchOutcome::NotSent { reason };
            }
            Err(DbfiPostError::Transport(reason)) => {
                return DbfiCancelDispatchOutcome::Unknown { reason };
            }
        };
        let Ok(observed_at) = clock.now() else {
            return DbfiCancelDispatchOutcome::Unknown {
                reason: "post_dispatch_clock_failure".to_owned(),
            };
        };
        parse_cancel_wire_response(
            resp.status,
            &resp.body,
            prepared.market,
            prepared.expected_original_order_no,
            &prepared.expected_symbol,
            quantity,
            observed_at,
        )
    }
}
