//! Guarded Binance Spot/Linear order, cancel, and conditional protective exit client.
use std::fmt;

use qb_types::time::{Clock, Deadline};

use crate::{
    adapters::{
        binance::{
            env::{require_mock_env_for_write, validate_binance_write_scope},
            http::BinanceTransport,
            order::{BinanceCancelOrderRequest, BinanceNewOrderRequest},
            order_fingerprint::{
                binance_cancel_fingerprint, binance_order_fingerprint, map_connector_error,
            },
            order_gate::{
                authorize_binance_write, validate_binance_guard_identity, BinanceWriteGuard,
            },
            order_ledger::{
                claim_binance_intent, verify_original_order_in_ledger, BinanceClaimSlot,
                BinanceDispatchRecordCtx,
            },
            order_ledger_finish::{finish_cancel_dispatch, finish_order_dispatch},
            order_outcomes::{
                BinanceCancelSubmitOutcome, BinanceOrderError, BinanceOrderSubmitOutcome,
            },
            order_validate::{
                resolve_client_order_id, validate_and_compute_order_notional,
                zero_binance_cancel_notional,
            },
            order_validate_exit::validate_cancel_request_basics,
            order_wire::{serialize_and_verify_cancel_order, serialize_and_verify_new_order},
            types::parse_binance_symbol,
            BinanceConfig,
        },
        cex_attribution::BinanceBrokerId,
    },
    core::Scope,
    order::OrderLedgerPort,
};

/// Guarded Binance single-dispatch order/cancel/algoOrder client separated from `Broker<ReadOnly>`.
///
/// [`BinanceOrderClient::submit_order`] requires both [`BinanceWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{BinanceNewOrderRequest, BinanceOrderClient, Scope};
/// async fn unguarded_binance_submit(
///     client: &BinanceOrderClient, scope: &Scope, req: &BinanceNewOrderRequest,
///     clock: &FixedClock, deadline: Deadline,
/// ) {
///     let _ = client.submit_order(scope, req, clock, deadline).await;
/// }
/// ```
///
/// [`BinanceOrderClient::cancel_order`] requires both [`BinanceWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{BinanceCancelOrderRequest, BinanceOrderClient, Scope};
/// async fn unguarded_binance_cancel(
///     client: &BinanceOrderClient, scope: &Scope, req: &BinanceCancelOrderRequest,
///     clock: &FixedClock, deadline: Deadline,
/// ) {
///     let _ = client.cancel_order(scope, req, clock, deadline).await;
/// }
/// ```
///
/// [`BinanceOrderClient::submit_attached_exit`] requires both [`BinanceWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{BinanceAttachedExitRequest, BinanceOrderClient, Scope};
/// async fn unguarded_binance_exit(
///     client: &BinanceOrderClient, scope: &Scope, req: &BinanceAttachedExitRequest,
///     clock: &FixedClock, deadline: Deadline,
/// ) {
///     let _ = client.submit_attached_exit(scope, req, clock, deadline).await;
/// }
/// ```
///
/// [`BinanceOrderClient::cancel_algo_order`] requires both [`BinanceWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{BinanceCancelAlgoOrderRequest, BinanceOrderClient, Scope};
/// async fn unguarded_binance_cancel_algo(
///     client: &BinanceOrderClient, scope: &Scope, req: &BinanceCancelAlgoOrderRequest,
///     clock: &FixedClock, deadline: Deadline,
/// ) {
///     let _ = client.cancel_algo_order(scope, req, clock, deadline).await;
/// }
/// ```
///
/// Crate-private raw wire dispatch helpers cannot be called outside `quantus-connector`:
///
/// ```compile_fail,E0624
/// use qb_types::time::FixedClock;
/// use quantus_connector::BinanceOrderClient;
/// fn bypass_private_binance_dispatch() {
///     let _ = BinanceOrderClient::dispatch_new_order_wire::<FixedClock>;
/// }
/// ```
pub struct BinanceOrderClient {
    pub(crate) transport: BinanceTransport,
    pub(crate) dry_run: bool,
    pub(crate) attribution: Option<BinanceBrokerId>,
}

impl fmt::Debug for BinanceOrderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BinanceOrderClient")
            .field("env", &self.transport.env.as_wire_str())
            .field("dry_run", &self.dry_run)
            .field("spot_configured", &self.transport.spot_origin.is_some())
            .field("linear_configured", &self.transport.linear_origin.is_some())
            .field("max_pages", &self.transport.max_pages)
            .finish()
    }
}

impl BinanceOrderClient {
    /// Layer 4 guard: blocks `BinanceEnv::Prod` and any live/non-mock Binance hosts at construction.
    pub fn new(config: BinanceConfig) -> Result<Self, BinanceOrderError> {
        require_mock_env_for_write(
            config.env,
            config.spot_base_url.as_deref(),
            config.linear_base_url.as_deref(),
        )?;
        let dry_run = config.dry_run;
        let transport = BinanceTransport::new(config).map_err(map_connector_error)?;
        Ok(Self {
            transport,
            dry_run,
            attribution: None,
        })
    }

    pub fn is_dry_run(&self) -> bool {
        self.dry_run
    }

    /// Submits a single Spot (`/api/v3/order`) or Linear (`/fapi/v1/order`) order with double evidence.
    pub async fn submit_order<L, C>(
        &self,
        guard: &BinanceWriteGuard<'_>,
        request: &BinanceNewOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BinanceOrderSubmitOutcome, BinanceOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        self.guard_client_pre_send(guard.scope)?;
        let parsed = parse_binance_symbol(guard.scope.product, &request.symbol)
            .map_err(map_connector_error)?;
        validate_binance_guard_identity(guard, &parsed.canonical, Some(request.side))?;
        let effective_cid = self.attributed_client_order_id(resolve_client_order_id(
            guard.intent_key,
            request.client_order_id.as_deref(),
        )?)?;
        let notional = validate_and_compute_order_notional(guard.scope, &parsed, request)?;
        let fingerprint = binance_order_fingerprint(guard.scope, request)?;
        let now = clock.now().map_err(|_| BinanceOrderError::ClockFailure)?;
        let grant = authorize_binance_write(guard, &notional, &fingerprint, now)?;
        let prepared =
            serialize_and_verify_new_order(guard.scope, &parsed, request, &effective_cid)?;
        let attempt_id =
            match claim_binance_intent(ledger, guard, &fingerprint, &effective_cid, &notional, now)
                .await?
            {
                BinanceClaimSlot::Acquired(id) => id,
                BinanceClaimSlot::Existing(record) => {
                    return Ok(BinanceOrderSubmitOutcome::AlreadyRecorded { record });
                }
            };
        let dispatch = self
            .dispatch_new_order_wire(grant, guard.scope, prepared, clock, deadline)
            .await;
        let ctx = BinanceDispatchRecordCtx {
            intent_key: guard.intent_key,
            attempt_id,
            client_order_id: effective_cid,
            requested_qty: &notional.requested_qty,
            claimed_at: now,
        };
        Ok(finish_order_dispatch(ledger, ctx, dispatch, clock).await)
    }

    /// Cancels a single ledger-verified Spot or Linear order (`DELETE /api/v3/order` or `/fapi/v1/order`).
    pub async fn cancel_order<L, C>(
        &self,
        guard: &BinanceWriteGuard<'_>,
        request: &BinanceCancelOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BinanceCancelSubmitOutcome, BinanceOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        self.guard_client_pre_send(guard.scope)?;
        let parsed = parse_binance_symbol(guard.scope.product, &request.symbol)
            .map_err(map_connector_error)?;
        validate_binance_guard_identity(guard, &parsed.canonical, None)?;
        validate_cancel_request_basics(guard.scope, guard.intent_key, request, &parsed.canonical)?;
        let fingerprint = binance_cancel_fingerprint(guard.scope, request)?;
        let notional = zero_binance_cancel_notional(guard.policy)?;
        let now = clock.now().map_err(|_| BinanceOrderError::ClockFailure)?;
        let grant = authorize_binance_write(guard, &notional, &fingerprint, now)?;
        verify_original_order_in_ledger(ledger, guard.scope, request, &parsed.canonical).await?;
        let prepared = serialize_and_verify_cancel_order(guard.scope, &parsed, request)?;
        let cancel_cid = guard.intent_key.client_order_id();
        let attempt_id =
            match claim_binance_intent(ledger, guard, &fingerprint, &cancel_cid, &notional, now)
                .await?
            {
                BinanceClaimSlot::Acquired(id) => id,
                BinanceClaimSlot::Existing(record) => {
                    return Ok(BinanceCancelSubmitOutcome::AlreadyRecorded { record });
                }
            };
        let dispatch = self
            .dispatch_cancel_order_wire(grant, guard.scope, prepared, clock, deadline)
            .await;
        let ctx = BinanceDispatchRecordCtx {
            intent_key: guard.intent_key,
            attempt_id,
            client_order_id: cancel_cid,
            requested_qty: &notional.requested_qty,
            claimed_at: now,
        };
        Ok(finish_cancel_dispatch(ledger, ctx, dispatch, clock).await)
    }

    /// Applies the optional attribution prefix; never shorten an ID to fit it.
    fn attributed_client_order_id(&self, resolved: String) -> Result<String, BinanceOrderError> {
        match &self.attribution {
            None => Ok(resolved),
            Some(code) => code.attribute_client_order_id(&resolved),
        }
        .map_err(map_connector_error)
    }

    pub(crate) fn guard_client_pre_send(&self, scope: &Scope) -> Result<(), BinanceOrderError> {
        require_mock_env_for_write(
            self.transport.env,
            self.transport.spot_origin.as_deref(),
            self.transport.linear_origin.as_deref(),
        )?;
        validate_binance_write_scope(scope)?;
        if self.dry_run {
            return Err(BinanceOrderError::policy_rejected("binance_dry_run_active"));
        }
        Ok(())
    }
}
