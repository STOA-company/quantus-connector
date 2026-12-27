//! Guarded KB Securities (`B2C REST`) order and single-cancel client separated from `Broker<ReadOnly>`.
use std::fmt;

use qb_types::time::{Clock, Deadline};

use crate::{
    adapters::kb::{
        env::{require_kb_mock_env_for_write, validate_kb_write_scope},
        errors::{KbOrderError, KB_US_INTEGRATED_MARGIN_UNSUPPORTED},
        http::KbTransport,
        order::{
            KbCancelOrderRequest, KbCancelSubmitOutcome, KbNewOrderRequest, KbOrderDispatchOutcome,
            KbOrderSubmitOutcome,
        },
        order_cancel::execute_kb_cancel_order,
        order_fingerprint::{kb_order_fingerprint, validate_kb_order_economics},
        order_gate::{
            authorize_kb_write, validate_kb_guard_identity, KbDispatchGrant, KbWriteGuard,
        },
        order_ledger::{build_kb_claim, interpret_kb_claim, KbClaimSlot, KbRecordCtx},
        order_outcome::{
            check_account_not_locally_frozen, record_kb_order_outcome, FrozenAccounts,
        },
        order_wire::{dispatch_kb_order_post, prepare_new_order_wire, KbOrderDispatchCtx},
        types::KbConfig,
    },
    core::Market,
    order::OrderLedgerPort,
    CancelLedgerPort,
};

/// Dedicated KB Securities single-POST order/cancel client separated from `Broker<ReadOnly>`.
///
/// [`KbOrderClient::submit_order`] cannot be called without a [`KbWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{KbNewOrderRequest, KbOrderClient, Scope};
/// async fn unguarded_kb_submit(
///     client: &KbOrderClient,
///     scope: &Scope,
///     req: &KbNewOrderRequest,
///     clock: &FixedClock,
///     deadline: Deadline,
/// ) {
///     let _ = client.submit_order(scope, req, clock, deadline).await;
/// }
/// ```
///
/// [`KbOrderClient::cancel_order`] cannot be called without a [`KbWriteGuard`] and [`CancelLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{KbCancelOrderRequest, KbOrderClient, Scope};
/// async fn unguarded_kb_cancel(
///     client: &KbOrderClient,
///     scope: &Scope,
///     req: &KbCancelOrderRequest,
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
/// use quantus_connector::KbOrderClient;
/// fn bypass_private_kb_dispatch() {
///     let _ = KbOrderClient::dispatch_new_order_wire;
/// }
/// ```
pub struct KbOrderClient {
    transport: KbTransport,
    locally_frozen_accounts: FrozenAccounts,
}

impl fmt::Debug for KbOrderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let frozen_count = self
            .locally_frozen_accounts
            .lock()
            .map(|g| g.len())
            .unwrap_or(usize::MAX);
        f.debug_struct("KbOrderClient")
            .field("env", &self.transport.env.as_wire_str())
            .field("origin", &self.transport.origin)
            .field("bound_account", &"[REDACTED]")
            .field("us_venue", &self.transport.us_venue)
            .field("is_integrated", &self.transport.is_integrated)
            .field("allow_overseas", &self.transport.allow_overseas)
            .field("dry_run", &self.transport.dry_run)
            .field("locally_frozen_accounts_count", &frozen_count)
            .finish()
    }
}

impl KbOrderClient {
    /// Builds a guarded KB order client (blocks `KbEnv::Prod` and any non-loopback origin).
    pub fn new(config: KbConfig) -> Result<Self, KbOrderError> {
        require_kb_mock_env_for_write(config.env, &config.base_url)?;
        let transport = KbTransport::new(config)?;
        Ok(Self {
            transport,
            locally_frozen_accounts: FrozenAccounts::default(),
        })
    }

    /// Submits a single KR (`ssam1801`/`ssam1802`) or US (`skam2101`) limit order through the
    /// 5-layer mock guard, US Global One Market fail-closed lock, double-evidence gate,
    /// XLSX length check, and atomic `OrderLedgerPort::claim_sending` before at most 1 POST.
    pub async fn submit_order<L, C>(
        &self,
        guard: &KbWriteGuard<'_>,
        request: &KbNewOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KbOrderSubmitOutcome, KbOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        self.transport.require_mock_for_write()?;
        validate_kb_write_scope(
            guard.scope,
            self.transport.env,
            &self.transport.bound_account,
            self.transport.allow_overseas,
            self.transport.dry_run,
        )?;
        check_account_not_locally_frozen(&self.locally_frozen_accounts, &guard.scope.account_ref)?;
        if guard.scope.market == Market::Us && !self.transport.is_integrated {
            return Err(KbOrderError::pre_send_rejected(
                KB_US_INTEGRATED_MARGIN_UNSUPPORTED,
            ));
        }
        let econ = validate_kb_order_economics(guard.scope, request, self.transport.us_venue)?;
        validate_kb_guard_identity(guard, &econ.norm_symbol, Some(request.side))?;
        let now = clock.now().map_err(|_| KbOrderError::ClockFailure)?;
        let fingerprint = kb_order_fingerprint(
            guard.scope,
            guard.intent_key,
            request,
            self.transport.us_venue,
        )?;
        let grant = authorize_kb_write(guard, econ.notional, &econ.currency, &fingerprint, now)?;
        let prepared = prepare_new_order_wire(guard.scope.market, request.side, &econ)?;

        let client_order_id = guard.intent_key.client_order_id();
        let claim = build_kb_claim(
            guard,
            &fingerprint,
            &client_order_id,
            &request.quantity,
            &econ.currency,
            now,
        );
        let attempt_id = match interpret_kb_claim(&claim, ledger.claim_sending(&claim).await)? {
            KbClaimSlot::Acquired(id) => id,
            KbClaimSlot::Existing(record) => {
                return Ok(KbOrderSubmitOutcome::AlreadyRecorded { record });
            }
        };

        let ctx = KbOrderDispatchCtx {
            scope: guard.scope,
            side: request.side,
            quantity: &request.quantity,
            econ: &econ,
            prepared,
        };
        let outcome = self
            .dispatch_new_order_wire(grant, ctx, clock, deadline)
            .await;
        let rec_ctx = KbRecordCtx {
            intent_key: guard.intent_key,
            attempt_id,
            client_order_id,
            claimed_at: now,
        };
        Ok(record_kb_order_outcome(
            ledger,
            &self.locally_frozen_accounts,
            rec_ctx,
            outcome,
            clock,
        )
        .await)
    }

    /// Claims a cumulative cancellation link, then verifies the original order against KB
    /// (`SSQM2341` / `SPQM2204`) before at most one `ssam1806` / `skam2102` POST.
    pub async fn cancel_order<L, C>(
        &self,
        guard: &KbWriteGuard<'_>,
        request: &KbCancelOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KbCancelSubmitOutcome, KbOrderError>
    where
        L: CancelLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        execute_kb_cancel_order(
            &self.transport,
            &self.locally_frozen_accounts,
            guard,
            request,
            ledger,
            clock,
            deadline,
        )
        .await
    }

    pub(crate) async fn dispatch_new_order_wire<C: Clock + ?Sized>(
        &self,
        grant: KbDispatchGrant,
        ctx: KbOrderDispatchCtx<'_>,
        clock: &C,
        deadline: Deadline,
    ) -> KbOrderDispatchOutcome {
        dispatch_kb_order_post(&self.transport, grant, ctx, clock, deadline).await
    }
}
