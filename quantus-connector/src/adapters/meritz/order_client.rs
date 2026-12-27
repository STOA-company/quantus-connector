//! Guarded Meritz KR/US single-POST order, modify, and cancel client separated from `Broker<ReadOnly>`.
use std::{
    collections::BTreeSet,
    fmt,
    sync::{Arc, Mutex},
};

use qb_types::time::{Clock, Deadline};

use crate::{
    adapters::meritz::{
        env::{require_mock_loopback_for_write, validate_meritz_write_scope},
        http::MeritzTransport,
        order::{
            MeritzCancelOrderRequest, MeritzCancelSubmitOutcome, MeritzModifyOrderRequest,
            MeritzNewOrderRequest, MeritzOrderDispatchOutcome, MeritzOrderSubmitOutcome,
        },
        order_cancel::execute_cancel_order,
        order_change::{execute_modify_order, MeritzChangeCtx},
        order_dispatch::{
            dispatch_order_wire, record_order_outcome, OrderPostMeta, OutcomeRecordCtx,
        },
        order_fingerprint::{
            enforce_meritz_write_locks, meritz_order_fingerprint, validate_order_economics,
        },
        order_gate::{
            authorize_meritz_write, validate_meritz_guard_identity, MeritzDispatchGrant,
            MeritzWriteGuard,
        },
        order_ledger::{
            claim_meritz_intent, ensure_account_not_locally_frozen, LocalFrozenAccounts,
            MeritzClaimSlot,
        },
        order_wire::{serialize_new_order_wire, PreparedMeritzWrite},
        types::MeritzConfig,
        write_errors::MeritzOrderError,
    },
    order::OrderLedgerPort,
    CancelLedgerPort,
};

/// Dedicated Meritz KR/US single-POST order, modify, and cancel client separated from `Broker<ReadOnly>`.
///
/// [`MeritzOrderClient::submit_order`] requires both [`MeritzWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{MeritzNewOrderRequest, MeritzOrderClient, Scope};
/// async fn unguarded_meritz_submit(
///     client: &MeritzOrderClient, scope: &Scope, req: &MeritzNewOrderRequest,
///     clock: &FixedClock, deadline: Deadline,
/// ) {
///     let _ = client.submit_order(scope, req, clock, deadline).await;
/// }
/// ```
///
/// [`MeritzOrderClient::modify_order`] requires both [`MeritzWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{MeritzModifyOrderRequest, MeritzOrderClient, Scope};
/// async fn unguarded_meritz_modify(
///     client: &MeritzOrderClient, scope: &Scope, req: &MeritzModifyOrderRequest,
///     clock: &FixedClock, deadline: Deadline,
/// ) {
///     let _ = client.modify_order(scope, req, clock, deadline).await;
/// }
/// ```
///
/// [`MeritzOrderClient::cancel_order`] requires both [`MeritzWriteGuard`] and [`CancelLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{MeritzCancelOrderRequest, MeritzOrderClient, Scope};
/// async fn unguarded_meritz_cancel(
///     client: &MeritzOrderClient, scope: &Scope, req: &MeritzCancelOrderRequest,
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
/// use quantus_connector::MeritzOrderClient;
/// fn bypass_private_meritz_wire() {
///     let _ = MeritzOrderClient::dispatch_new_order_wire::<FixedClock>;
/// }
/// ```
pub struct MeritzOrderClient {
    transport: MeritzTransport,
    locally_frozen_accounts: LocalFrozenAccounts,
}

impl fmt::Debug for MeritzOrderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MeritzOrderClient")
            .field("env", &self.transport.env.as_wire_str())
            .field("origin", &self.transport.origin)
            .field("spec_verified", &self.transport.spec_verified)
            .field("allow_live_orders", &self.transport.allow_live_orders)
            .field("dry_run", &self.transport.dry_run)
            .field("allow_overseas", &self.transport.allow_overseas)
            .field("us_venue", &self.transport.us_venue)
            .field("bound_account", &"[REDACTED]")
            .finish()
    }
}

impl MeritzOrderClient {
    /// Builds a guarded Meritz order client (blocks `Prod`, `virtual_account`, and non-loopback).
    pub fn new(config: MeritzConfig) -> Result<Self, MeritzOrderError> {
        require_mock_loopback_for_write(config.env, config.virtual_account, &config.base_url)?;
        let transport = MeritzTransport::new(config)?;
        Ok(Self {
            transport,
            locally_frozen_accounts: Arc::new(Mutex::new(BTreeSet::new())),
        })
    }

    pub(crate) async fn dispatch_new_order_wire<C: Clock + ?Sized>(
        &self,
        grant: MeritzDispatchGrant,
        prepared: PreparedMeritzWrite,
        meta: OrderPostMeta<'_>,
        clock: &C,
        deadline: Deadline,
    ) -> MeritzOrderDispatchOutcome {
        dispatch_order_wire(&self.transport, grant, prepared, meta, clock, deadline).await
    }

    /// Submits a single KR (`/trading/v1/orders/{buy,sell}`) or US
    /// (`/trading/v1/overseas/orders/{buy,sell}`) limit order through double write locks,
    /// double-evidence policy+approval guard, generation-fenced atomic claim, and 1-shot POST.
    pub async fn submit_order<L, C>(
        &self,
        guard: &MeritzWriteGuard<'_>,
        request: &MeritzNewOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<MeritzOrderSubmitOutcome, MeritzOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        enforce_meritz_write_locks(&self.transport, guard.scope)?;
        validate_meritz_write_scope(guard.scope, self.transport.allow_overseas)?;
        ensure_account_not_locally_frozen(
            &self.locally_frozen_accounts,
            &guard.scope.account_ref,
            &guard.intent_key.account_id,
        )?;
        let econ = validate_order_economics(
            guard.scope,
            &request.symbol,
            request.order_type,
            &request.quantity,
            request.price.as_ref(),
            self.transport.us_venue,
            request.us_venue,
        )?;
        validate_meritz_guard_identity(guard, &econ.norm_symbol, Some(request.side))?;
        let now = clock.now().map_err(|_| MeritzOrderError::ClockFailure)?;
        if let Err(reason) = self.transport.check_token_valid(now) {
            return Err(MeritzOrderError::pre_send_rejected(reason));
        }

        let fingerprint = meritz_order_fingerprint(guard.scope, guard.intent_key, request)?;
        let grant =
            authorize_meritz_write(guard, econ.notional, &econ.currency, &fingerprint, now)?;
        let prepared = serialize_new_order_wire(guard.scope.market, request.side, &econ)?;

        let client_order_id = guard.intent_key.client_order_id();
        let attempt_id = match claim_meritz_intent(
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
            MeritzClaimSlot::Acquired(id) => id,
            MeritzClaimSlot::Existing(record) => {
                return Ok(MeritzOrderSubmitOutcome::AlreadyRecorded { record });
            }
        };

        let meta = OrderPostMeta {
            scope: guard.scope,
            original_order_id: None,
            symbol: &econ.norm_symbol,
            side: request.side,
            quantity: &request.quantity,
            price: &econ.price,
            send_now: now,
        };
        let outcome = self
            .dispatch_new_order_wire(grant, prepared, meta, clock, deadline)
            .await;
        let rec_ctx = OutcomeRecordCtx {
            intent_key: guard.intent_key,
            attempt_id,
            client_order_id,
            claimed_at: now,
            locally_frozen_accounts: &self.locally_frozen_accounts,
        };
        Ok(record_order_outcome(ledger, rec_ctx, outcome, clock).await)
    }

    /// Modifies a single KR or US limit order (`modify` strictly requires US history venue match).
    pub async fn modify_order<L, C>(
        &self,
        guard: &MeritzWriteGuard<'_>,
        request: &MeritzModifyOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<MeritzOrderSubmitOutcome, MeritzOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        let ctx = MeritzChangeCtx {
            transport: &self.transport,
            locally_frozen_accounts: &self.locally_frozen_accounts,
        };
        execute_modify_order(&ctx, guard, request, ledger, clock, deadline).await
    }

    /// Cancels a single KR or US order (`cancel` permits suffix-less `iscd: "AAPL"` US rows).
    pub async fn cancel_order<L, C>(
        &self,
        guard: &MeritzWriteGuard<'_>,
        request: &MeritzCancelOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<MeritzCancelSubmitOutcome, MeritzOrderError>
    where
        L: CancelLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        let ctx = MeritzChangeCtx {
            transport: &self.transport,
            locally_frozen_accounts: &self.locally_frozen_accounts,
        };
        execute_cancel_order(&ctx, guard, request, ledger, clock, deadline).await
    }
}
