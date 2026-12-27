//! Guarded LS KR/US single-POST order & cancel client enforcing double evidence and safety locks.
use std::{fmt, time::Duration};

use qb_types::time::{Clock, Deadline};
use rust_decimal::Decimal;

use crate::{
    adapters::ls::{
        env::{require_mock_env_and_host_for_write, validate_ls_write_scope},
        errors::LsOrderError,
        http::LsTransport,
        order::{
            LsCancelDispatchOutcome, LsCancelOrderRequest, LsCancelSubmitOutcome,
            LsNewOrderRequest, LsOrderDispatchOutcome, LsOrderSubmitOutcome,
        },
        order_cancel_ledger::{check_existing_ls_cancel, claim_ls_cancel, record_cancel_outcome},
        order_client_id::{ls_cancel_client_order_id, ls_new_order_client_order_id},
        order_fingerprint::{ls_cancel_fingerprint, ls_order_fingerprint},
        order_gate::{authorize_ls_write, validate_ls_guard_identity, LsWriteGuard},
        order_ledger::{
            check_existing_ls_intent, extract_cancel_prior_baseline, ls_claim_request,
            record_order_outcome, resolve_ls_claim, verify_original_order_in_ledger, LsClaimSlot,
        },
        order_preflight::{preflight_cancel, verify_broker_account_before_write},
        order_validate::{
            enforce_ls_write_locks, validate_cancel_inputs, validate_new_order_economics,
        },
        order_wire::serialize_and_verify_new_order,
        order_wire_cancel::serialize_and_verify_cancel_order,
        types::LsConfig,
    },
    order::OrderLedgerPort,
    CancelLedgerPort, DEFAULT_CANCEL_LEASE_SECS,
};

/// Dedicated LS KR/US single-POST order & cancel client separated from `Broker<ReadOnly>`.
///
/// [`LsOrderClient::submit_order`] cannot be called without [`LsWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{LsNewOrderRequest, LsOrderClient, Scope};
/// async fn unguarded_ls_submit(
///     client: &LsOrderClient, scope: &Scope, req: &LsNewOrderRequest,
///     clock: &FixedClock, deadline: Deadline,
/// ) {
///     let _ = client.submit_order(scope, req, clock, deadline).await;
/// }
/// ```
///
/// [`LsOrderClient::cancel_order`] cannot be called without [`LsWriteGuard`] and [`CancelLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{LsCancelOrderRequest, LsOrderClient, Scope};
/// async fn unguarded_ls_cancel(
///     client: &LsOrderClient, scope: &Scope, req: &LsCancelOrderRequest,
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
/// use quantus_connector::LsOrderClient;
/// fn bypass_private_ls_order_wire() {
///     let _ = LsOrderClient::dispatch_new_order_wire::<FixedClock>;
/// }
/// ```
///
/// ```compile_fail,E0624
/// use qb_types::time::FixedClock;
/// use quantus_connector::LsOrderClient;
/// fn bypass_private_ls_cancel_wire() {
///     let _ = LsOrderClient::dispatch_cancel_order_wire::<FixedClock>;
/// }
/// ```
pub struct LsOrderClient {
    pub(super) transport: LsTransport,
}

impl fmt::Debug for LsOrderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LsOrderClient")
            .field("transport", &self.transport)
            .finish()
    }
}

impl LsOrderClient {
    /// Layer 4 construction guard: blocks `LsEnv::Prod`, prod LS hosts, and non-loopback hosts.
    pub fn new(config: LsConfig) -> Result<Self, LsOrderError> {
        require_mock_env_and_host_for_write(config.env, &config.base_url)?;
        let transport = LsTransport::new(config)?;
        Ok(Self { transport })
    }

    /// Submits a single KR (`CSPAT00601`) or US (`COSAT00301`) order through safety locks,
    /// double-evidence guard, wire re-verification, and atomic `OrderLedgerPort::claim_sending`.
    pub async fn submit_order<L, C>(
        &self,
        guard: &LsWriteGuard<'_>,
        request: &LsNewOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<LsOrderSubmitOutcome, LsOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        enforce_ls_write_locks(&self.transport, guard.scope)?;
        validate_ls_write_scope(guard.scope, self.transport.allow_overseas)?;
        let econ = validate_new_order_economics(
            &self.transport,
            guard.scope,
            request,
            guard.market_reference_price,
        )?;
        validate_ls_guard_identity(guard, &econ.norm_symbol, Some(request.side))?;
        let deadline = sending_deadline(deadline)?;
        let now = clock.now().map_err(|_| LsOrderError::ClockFailure)?;
        let fingerprint = ls_order_fingerprint(
            guard.scope,
            guard.intent_key,
            request,
            guard.market_reference_price,
        )?;
        let grant = authorize_ls_write(guard, econ.notional, &econ.currency, &fingerprint, now)?;
        let prepared = serialize_and_verify_new_order(guard.scope.market, request, &econ)?;

        if let Some(existing) =
            check_existing_ls_intent(ledger, guard.intent_key, &fingerprint).await?
        {
            return Ok(LsOrderSubmitOutcome::AlreadyRecorded { record: existing });
        }
        let client_order_id =
            ls_new_order_client_order_id(guard.scope.market, econ.us_venue, guard.intent_key)?;
        let claim = ls_claim_request(
            guard,
            &fingerprint,
            &client_order_id,
            &request.quantity,
            &econ.currency,
            now,
        );
        let attempt_id = match resolve_ls_claim(&claim, ledger.claim_sending(&claim).await)? {
            LsClaimSlot::Acquired(id) => id,
            LsClaimSlot::Existing(record) => {
                return Ok(LsOrderSubmitOutcome::AlreadyRecorded { record });
            }
        };
        let preflight = if self.transport.verify_account_before_write {
            verify_broker_account_before_write(&self.transport, guard.scope, clock, deadline).await
        } else {
            Ok(())
        };
        let outcome = match preflight {
            Ok(()) => {
                self.dispatch_new_order_wire(grant, guard.scope, request, prepared, clock, deadline)
                    .await
            }
            Err(err) => LsOrderDispatchOutcome::NotSent {
                reason: err.to_string(),
            },
        };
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

    /// Cancels a single ledger-verified KR (`CSPAT00801`) or US (`COSAT00301` `08`) order.
    pub async fn cancel_order<L, C>(
        &self,
        guard: &LsWriteGuard<'_>,
        request: &LsCancelOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<LsCancelSubmitOutcome, LsOrderError>
    where
        L: CancelLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        enforce_ls_write_locks(&self.transport, guard.scope)?;
        validate_ls_write_scope(guard.scope, self.transport.allow_overseas)?;
        let validated = validate_cancel_inputs(&self.transport, guard, request)?;
        validate_ls_guard_identity(guard, &validated.norm_symbol, None)?;
        let deadline = sending_deadline(deadline)?;
        let now = clock.now().map_err(|_| LsOrderError::ClockFailure)?;
        let fingerprint = ls_cancel_fingerprint(guard.scope, guard.intent_key, request)?;
        let grant =
            authorize_ls_write(guard, Decimal::ZERO, &validated.currency, &fingerprint, now)?;

        if let Some(record) = check_existing_ls_cancel(
            ledger,
            guard.intent_key,
            &request.original_intent_key,
            &fingerprint,
        )
        .await?
        {
            return Ok(LsCancelSubmitOutcome::AlreadyRecorded { record });
        }

        let parent =
            verify_original_order_in_ledger(ledger, guard.scope, request, &validated).await?;
        let prior = extract_cancel_prior_baseline(&parent)?;
        let prepared = serialize_and_verify_cancel_order(guard.scope.market, &validated)?;
        let client_order_id = ls_cancel_client_order_id(guard, &validated, &prior)?;
        let attempt_id = match claim_ls_cancel(
            ledger,
            guard,
            request,
            &fingerprint,
            &client_order_id,
            &validated.currency,
            now,
        )
        .await?
        {
            LsClaimSlot::Acquired(id) => id,
            LsClaimSlot::Existing(record) => {
                return Ok(LsCancelSubmitOutcome::AlreadyRecorded { record })
            }
        };
        let outcome = match preflight_cancel(
            &self.transport,
            guard.scope,
            &validated,
            &prior,
            clock,
            deadline,
        )
        .await
        {
            Ok(()) => {
                self.dispatch_cancel_order_wire(
                    grant,
                    guard.scope,
                    &request.quantity,
                    prepared,
                    clock,
                    deadline,
                )
                .await
            }
            Err(err) => LsCancelDispatchOutcome::NotSent {
                reason: err.to_string(),
            },
        };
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
}

// A preflight and its POST share the caller's deadline and must finish within the sending lease.
fn sending_deadline(deadline: Deadline) -> Result<Deadline, LsOrderError> {
    let remaining = deadline
        .remaining()
        .ok_or_else(|| LsOrderError::pre_send_rejected("ls_dispatch_deadline_elapsed"))?;
    let lease = Duration::from_secs(DEFAULT_CANCEL_LEASE_SECS);
    if remaining <= lease {
        return Ok(deadline);
    }
    Deadline::after(lease)
        .ok_or_else(|| LsOrderError::pre_send_rejected("ls_dispatch_deadline_overflow"))
}
