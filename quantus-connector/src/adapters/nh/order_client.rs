//! Guarded NH KR/US single-POST order & cancel client enforcing double evidence, single-clock ACK
//! timestamp reuse, and 5-layer Prod/live blocking.
use std::fmt;

use qb_types::time::{Clock, Deadline, UtcInstant};
use rust_decimal::Decimal;

use crate::{
    adapters::nh::{
        env::{require_mock_env_and_host_for_write, validate_nh_write_scope},
        errors::NhOrderError,
        http::NhTransport,
        mock_origin::validate_nh_write_origins,
        order::{
            NhCancelDispatchOutcome, NhCancelOrderRequest, NhCancelSubmitOutcome,
            NhNewOrderRequest, NhOrderDispatchOutcome, NhOrderSubmitOutcome,
        },
        order_fingerprint::{nh_cancel_fingerprint, nh_order_fingerprint},
        order_gate::{
            authorize_nh_write, validate_nh_guard_identity, NhDispatchGrant, NhWriteGuard,
        },
        order_ledger::{
            build_nh_claim, check_existing_nh_intent, claim_slot, nh_cancel_client_order_id,
            record_order_outcome, verify_original_order_in_ledger, NhClaimSlot,
        },
        order_ledger_cancel::record_cancel_outcome,
        order_validate::{
            enforce_nh_write_locks, validate_cancel_inputs, validate_new_order_economics,
        },
        order_wire::{
            serialize_and_verify_cancel_order, serialize_and_verify_new_order, NH_KR_BUY_PATH,
        },
        order_wire_reply::{
            execute_cancel_order_wire, execute_new_order_wire, CancelDispatchInput,
            OrderDispatchInput,
        },
        types::NhConfig,
    },
    core::{normalize_origin, Scope},
    order::OrderLedgerPort,
    CancelAttributionMode, CancelClaimRequest, CancelLedgerPort,
};

/// Dedicated NH KR/US single-POST cash limit order & cancel client separated from `Broker<ReadOnly>`.
///
/// [`NhOrderClient::submit_order`] cannot be called without [`NhWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{NhNewOrderRequest, NhOrderClient, Scope};
/// async fn unguarded_nh_submit(
///     client: &NhOrderClient, scope: &Scope, req: &NhNewOrderRequest,
///     clock: &FixedClock, deadline: Deadline,
/// ) {
///     let _ = client.submit_order(scope, req, clock, deadline).await;
/// }
/// ```
///
/// [`NhOrderClient::cancel_order`] cannot be called without [`NhWriteGuard`] and [`CancelLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{NhCancelOrderRequest, NhOrderClient, Scope};
/// async fn unguarded_nh_cancel(
///     client: &NhOrderClient, scope: &Scope, req: &NhCancelOrderRequest,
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
/// use quantus_connector::NhOrderClient;
/// fn bypass_private_nh_order_wire() {
///     let _ = NhOrderClient::dispatch_new_order_wire::<FixedClock>;
/// }
/// ```
///
/// ```compile_fail,E0624
/// use qb_types::time::FixedClock;
/// use quantus_connector::NhOrderClient;
/// fn bypass_private_nh_cancel_wire() {
///     let _ = NhOrderClient::dispatch_cancel_order_wire::<FixedClock>;
/// }
/// ```
pub struct NhOrderClient {
    transport: NhTransport,
}

impl fmt::Debug for NhOrderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NhOrderClient")
            .field("transport", &self.transport)
            .finish()
    }
}

impl NhOrderClient {
    /// Layer 4 construction guard: blocks `NhEnv::Prod`, NH vendor hosts, and non-loopback hosts.
    pub fn new(config: NhConfig) -> Result<Self, NhOrderError> {
        if config.allow_official_mock_server {
            // Opt-in: `Prod` is refused before any parsing, then both origins are normalized.
            if config.env.is_prod() {
                return Err(NhOrderError::pre_send_rejected("nh_live_mode_forbidden"));
            }
            let origin = normalize_origin(&config.base_url, NH_KR_BUY_PATH)?;
            let auth_origin = config.auth_base_url.as_deref().map_or_else(
                || Ok(origin.clone()),
                |raw| normalize_origin(raw, NH_KR_BUY_PATH),
            )?;
            validate_nh_write_origins(config.env, config.brand, &origin, &auth_origin, true)?;
        } else {
            require_mock_env_and_host_for_write(config.env, &config.base_url)?;
            if let Some(auth_url) = &config.auth_base_url {
                require_mock_env_and_host_for_write(config.env, auth_url)?;
            }
        }
        let transport = NhTransport::new(config)?;
        Ok(Self { transport })
    }

    #[cfg(test)]
    pub(crate) fn http_attempts(&self) -> usize {
        self.transport.http_attempts()
    }

    /// Submits a single KR (`cashBuy`/`cashSell`) or US (`buy`/`sell`) cash limit order through
    /// safety locks (`dry_run=false`, `allow_overseas`), double-evidence guard, wire verification,
    /// and atomic `OrderLedgerPort::claim_sending` before at most 1 POST.
    pub async fn submit_order<L, C>(
        &self,
        guard: &NhWriteGuard<'_>,
        request: &NhNewOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<NhOrderSubmitOutcome, NhOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        enforce_nh_write_locks(&self.transport)?;
        validate_nh_write_scope(guard.scope, self.transport.allow_overseas)?;
        self.transport
            .check_account_ref(guard.scope)
            .map_err(NhOrderError::pre_send_rejected)?;
        let econ = validate_new_order_economics(&self.transport, guard.scope, request)?;
        validate_nh_guard_identity(guard, &econ.norm_symbol, Some(request.side))?;
        let claimed_at = clock.now().map_err(|_| NhOrderError::ClockFailure)?;
        if let Err(reason) = self.transport.check_token_valid(claimed_at) {
            return Err(NhOrderError::pre_send_rejected(reason));
        }
        let fingerprint = nh_order_fingerprint(guard.scope, guard.intent_key, request)?;
        let grant = authorize_nh_write(
            guard,
            econ.notional,
            &econ.currency,
            &fingerprint,
            claimed_at,
        )?;
        let prepared = serialize_and_verify_new_order(
            guard.scope.market,
            self.transport.account_no(),
            request,
            &econ,
        )?;
        let client_order_id = guard.intent_key.client_order_id();
        let claim = build_nh_claim(
            guard,
            &fingerprint,
            &client_order_id,
            &request.quantity,
            &econ.currency,
            claimed_at,
        );
        let attempt_id = match claim_slot(&claim, ledger.claim_sending(&claim).await)? {
            NhClaimSlot::Acquired(id) => id,
            NhClaimSlot::Existing(record) => {
                return Ok(NhOrderSubmitOutcome::AlreadyRecorded { record });
            }
        };
        let input = OrderDispatchInput {
            request,
            validated_price: &econ.price,
            prepared,
            claimed_at,
        };
        let (outcome, observed_at) = self
            .dispatch_new_order_wire(grant, guard.scope, input, clock, deadline)
            .await;
        Ok(record_order_outcome(
            ledger,
            guard.intent_key,
            attempt_id,
            client_order_id,
            outcome,
            observed_at,
        )
        .await)
    }

    /// Cancels a single ledger-verified KR (`/krstock/order/v1/cancel`) or US
    /// (`/gbstock/order/v1/cancel`) order, rejecting any cancel record as original target.
    pub async fn cancel_order<L, C>(
        &self,
        guard: &NhWriteGuard<'_>,
        request: &NhCancelOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<NhCancelSubmitOutcome, NhOrderError>
    where
        L: CancelLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        enforce_nh_write_locks(&self.transport)?;
        validate_nh_write_scope(guard.scope, self.transport.allow_overseas)?;
        self.transport
            .check_account_ref(guard.scope)
            .map_err(NhOrderError::pre_send_rejected)?;
        let validated = validate_cancel_inputs(&self.transport, guard, request)?;
        validate_nh_guard_identity(guard, &validated.norm_symbol, None)?;
        let claimed_at = clock.now().map_err(|_| NhOrderError::ClockFailure)?;
        if let Err(reason) = self.transport.check_token_valid(claimed_at) {
            return Err(NhOrderError::pre_send_rejected(reason));
        }
        let fingerprint = nh_cancel_fingerprint(guard.scope, guard.intent_key, request)?;
        let grant = authorize_nh_write(
            guard,
            Decimal::ZERO,
            &validated.currency,
            &fingerprint,
            claimed_at,
        )?;
        if let Some(existing) =
            check_existing_nh_intent(ledger, guard.intent_key, &fingerprint).await?
        {
            return Ok(NhCancelSubmitOutcome::AlreadyRecorded { record: existing });
        }
        verify_original_order_in_ledger(ledger, guard.scope, request, &validated).await?;
        let prepared = serialize_and_verify_cancel_order(
            guard.scope.market,
            self.transport.account_no(),
            &validated,
        )?;
        let client_order_id = nh_cancel_client_order_id(guard.intent_key);
        let cancel_claim = CancelClaimRequest {
            claim: build_nh_claim(
                guard,
                &fingerprint,
                &client_order_id,
                &request.quantity,
                &validated.currency,
                claimed_at,
            ),
            parent_key: request.original_intent_key.clone(),
            attribution_mode: CancelAttributionMode::Cumulative,
            lease_secs: None,
        };
        let decision = ledger.claim_cancel_sending(&cancel_claim).await;
        let attempt_id = match claim_slot(&cancel_claim.claim, decision)? {
            NhClaimSlot::Acquired(id) => id,
            NhClaimSlot::Existing(record) => {
                return Ok(NhCancelSubmitOutcome::AlreadyRecorded { record });
            }
        };
        let input = CancelDispatchInput {
            quantity: &request.quantity,
            prepared,
            claimed_at,
        };
        let (outcome, observed_at) = self
            .dispatch_cancel_order_wire(grant, guard.scope, input, clock, deadline)
            .await;
        Ok(record_cancel_outcome(
            ledger,
            guard.intent_key,
            attempt_id,
            client_order_id,
            outcome,
            observed_at,
        )
        .await)
    }

    pub(crate) async fn dispatch_new_order_wire<C: Clock + ?Sized>(
        &self,
        grant: NhDispatchGrant,
        scope: &Scope,
        input: OrderDispatchInput<'_>,
        clock: &C,
        deadline: Deadline,
    ) -> (NhOrderDispatchOutcome, UtcInstant) {
        execute_new_order_wire(&self.transport, grant, scope, input, clock, deadline).await
    }

    pub(crate) async fn dispatch_cancel_order_wire<C: Clock + ?Sized>(
        &self,
        grant: NhDispatchGrant,
        scope: &Scope,
        input: CancelDispatchInput<'_>,
        clock: &C,
        deadline: Deadline,
    ) -> (NhCancelDispatchOutcome, UtcInstant) {
        execute_cancel_order_wire(&self.transport, grant, scope, input, clock, deadline).await
    }
}
