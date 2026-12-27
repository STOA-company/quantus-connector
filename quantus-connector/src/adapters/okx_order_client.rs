//! OKX V5 order client enforcing 2-stage policy/approval/ledger gate, `tag`, RWA guard, and single `NoRetry` POST.
use std::fmt;

use qb_http_client::NoRetry;
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::{
        okx::{OkxAccountConfig, OkxConfig, OkxSpotTdMode},
        okx_auth::{validate_auth_profile, OkxAuthProfile, OkxBrokerCode},
        okx_order::{
            OkxCancelOrderRequest, OkxCancelSubmitOutcome, OkxNewOrderRequest,
            OkxOrderDispatchOutcome, OkxOrderError, OkxOrderMarketSpec, OkxOrderSubmitOutcome,
            OkxPreparedOrderWire,
        },
        okx_order_fingerprint::{
            compute_order_notional, okx_batch_fingerprint, okx_cancel_fingerprint,
            okx_order_fingerprint, zero_cancel_notional,
        },
        okx_order_gate::{
            authorize_okx_write, validate_cancel_scope_product, validate_guard_identity,
            validate_okx_write_scope, validate_order_scope_product, OkxDispatchGrant,
            OkxWriteGuard,
        },
        okx_order_http::{
            build_verified_batch_wire, build_verified_single_wire, dispatch_cancel_wire,
            maybe_resolve_spot_td_mode, verify_and_dispatch_with_http, ClaimedOrderPlan,
            OkxHttpContext,
        },
        okx_order_ledger::{
            claim_okx_intent, finish_okx_cancel_dispatch, finish_okx_order_dispatch,
            DispatchRecordCtx, OkxClaimSlot,
        },
        okx_order_rwa::{check_rwa_symbol_confusion, validate_rwa_orders, OkxRwaGuard},
        okx_order_wire::{
            resolve_batch_cl_ord_ids, serialize_and_verify_cancel_order,
            validate_batch_homogeneity, OKX_SINGLE_ORDER_PATH,
        },
    },
    core::{normalize_origin, Scope},
    order::OrderLedgerPort,
    rwa::RwaRegistry,
};

/// OKX V5 order client enforcing 2-stage policy/approval/ledger gate, `tag`, `acctLv` spot
/// gate, optional RWA registry gate, and single `NoRetry` POST.
///
/// Internal wire dispatch cannot be called outside `quantus-connector`:
///
/// ```compile_fail,E0624
/// use qb_types::time::FixedClock;
/// use quantus_connector::OkxOrderClient;
/// fn bypass_private_dispatch() {
///     let _ = OkxOrderClient::verify_and_dispatch_prepared_wire::<FixedClock>;
/// }
/// ```
///
/// Public write methods cannot be called without an [`OkxWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{OkxNewOrderRequest, OkxOrderClient, Scope};
/// async fn unguarded_submit(
///     client: &OkxOrderClient,
///     scope: &Scope,
///     req: &OkxNewOrderRequest,
///     clock: &FixedClock,
///     deadline: Deadline,
/// ) {
///     let _ = client.submit_order(scope, req, None, clock, deadline).await;
/// }
/// ```
pub struct OkxOrderClient {
    origin: String,
    auth: OkxAuthProfile,
    broker_code: Option<OkxBrokerCode>,
    spot_config_max_age_secs: i64,
    rwa_guard: Option<OkxRwaGuard>,
    http: NoRetry,
}

impl fmt::Debug for OkxOrderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OkxOrderClient")
            .field("origin", &self.origin)
            .field("auth", &self.auth)
            .field("broker_code", &self.broker_code)
            .field("spot_config_max_age_secs", &self.spot_config_max_age_secs)
            .field("rwa_guard_configured", &self.rwa_guard.is_some())
            .finish()
    }
}

impl OkxOrderClient {
    /// Builds an OKX order client targeting a validated HTTP origin.
    pub fn new(config: OkxConfig) -> Result<Self, OkxOrderError> {
        validate_auth_profile(&config.auth).map_err(|err| OkxOrderError::InvalidConfig {
            reason: err.to_string(),
        })?;
        if config.spot_config_max_age_secs <= 0 {
            return Err(OkxOrderError::InvalidConfig {
                reason: "invalid_okx_spot_config_max_age_secs".to_owned(),
            });
        }
        let origin = normalize_origin(&config.base_url, OKX_SINGLE_ORDER_PATH).map_err(|_| {
            OkxOrderError::InvalidConfig {
                reason: "invalid_okx_order_base_url".to_owned(),
            }
        })?;
        crate::adapters::okx::okx_origin::require_okx_mock_origin_for_write(&origin)?;
        let http = NoRetry::new().map_err(|_| OkxOrderError::InvalidConfig {
            reason: "http_client_init_failed".to_owned(),
        })?;
        Ok(Self {
            origin,
            auth: config.auth,
            broker_code: config.broker_code,
            spot_config_max_age_secs: config.spot_config_max_age_secs,
            rwa_guard: None,
            http,
        })
    }

    /// Attaches a canonical [`RwaRegistry`] guard enforced before any HTTP call or ledger claim.
    pub fn with_rwa_guard(
        mut self,
        registry: RwaRegistry,
        max_age_secs: i64,
    ) -> Result<Self, OkxOrderError> {
        self.rwa_guard = Some(OkxRwaGuard::new(registry, max_age_secs)?);
        Ok(self)
    }

    /// Serializes and verifies a single new order payload without sending it yet.
    pub fn build_single_order_wire(
        &self,
        request: &OkxNewOrderRequest,
        spot_td_mode: Option<OkxSpotTdMode>,
    ) -> Result<OkxPreparedOrderWire, OkxOrderError> {
        build_verified_single_wire(request, spot_td_mode, self.require_broker_code()?, None)
    }

    /// Serializes and verifies a batch new order payload (`1..=20` rows) without sending it yet.
    pub fn build_batch_order_wire(
        &self,
        requests: &[OkxNewOrderRequest],
        spot_td_mode: Option<OkxSpotTdMode>,
    ) -> Result<OkxPreparedOrderWire, OkxOrderError> {
        build_verified_batch_wire(requests, spot_td_mode, self.require_broker_code()?, None)
    }

    /// Consumes a sealed [`OkxDispatchGrant`] and re-verifies every invariant before 1 POST.
    pub(crate) async fn verify_and_dispatch_prepared_wire<C: Clock + ?Sized>(
        &self,
        grant: OkxDispatchGrant,
        scope: &Scope,
        prepared: &OkxPreparedOrderWire,
        clock: &C,
        deadline: Deadline,
    ) -> Result<OkxOrderDispatchOutcome, OkxOrderError> {
        let code = self.require_broker_code()?;
        verify_and_dispatch_with_http(
            &self.http_ctx(),
            code,
            grant,
            scope,
            prepared,
            clock,
            deadline,
        )
        .await
    }

    /// Submits a single OKX order through the mandatory 2-stage policy/approval/ledger gate.
    pub async fn submit_order<L, C>(
        &self,
        guard: &OkxWriteGuard<'_>,
        request: &OkxNewOrderRequest,
        measured_spot_config: Option<&Observed<OkxAccountConfig>>,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<OkxOrderSubmitOutcome, OkxOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        validate_okx_write_scope(guard.scope)?;
        validate_order_scope_product(guard.scope, &request.market_spec)?;
        validate_guard_identity(guard)?;
        let rows = std::slice::from_ref(request);
        check_rwa_symbol_confusion(self.rwa_guard.as_ref(), guard.scope, rows)?;
        let fingerprint = okx_order_fingerprint(guard.scope, request)?;
        let notional = compute_order_notional(rows)?;
        let now = clock.now().map_err(|_| OkxOrderError::ClockFailure)?;
        let grant = authorize_okx_write(guard, &notional, &fingerprint, now)?;
        validate_rwa_orders(
            self.rwa_guard.as_ref(),
            guard.scope,
            guard.policy,
            rows,
            clock,
        )?;

        let code = self.require_broker_code()?;
        let spot_td_mode = maybe_resolve_spot_td_mode(
            &self.http_ctx(),
            matches!(request.market_spec, OkxOrderMarketSpec::Spot { .. }),
            guard.scope,
            measured_spot_config,
            self.spot_config_max_age_secs,
            clock,
            deadline,
        )
        .await?;
        let client_order_id = request
            .cl_ord_id
            .clone()
            .unwrap_or_else(|| guard.intent_key.client_order_id());
        let prepared =
            build_verified_single_wire(request, spot_td_mode, code, Some(&client_order_id))?;
        let plan = ClaimedOrderPlan {
            guard,
            grant,
            prepared,
            fingerprint,
            notional,
            client_order_id,
            claimed_at: now,
        };
        self.claim_and_dispatch_order(plan, ledger, clock, deadline)
            .await
    }

    /// Submits an OKX batch order (`1..=20` rows) through the mandatory 2-stage safety gate.
    pub async fn submit_batch_orders<L, C>(
        &self,
        guard: &OkxWriteGuard<'_>,
        requests: &[OkxNewOrderRequest],
        measured_spot_config: Option<&Observed<OkxAccountConfig>>,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<OkxOrderSubmitOutcome, OkxOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        validate_okx_write_scope(guard.scope)?;
        for req in requests {
            validate_order_scope_product(guard.scope, &req.market_spec)?;
        }
        validate_guard_identity(guard)?;
        check_rwa_symbol_confusion(self.rwa_guard.as_ref(), guard.scope, requests)?;
        validate_batch_homogeneity(requests)?;
        let row_cl_ord_ids = resolve_batch_cl_ord_ids(guard.intent_key, requests)?;
        let fingerprint = okx_batch_fingerprint(guard.scope, requests)?;
        let notional = compute_order_notional(requests)?;
        let now = clock.now().map_err(|_| OkxOrderError::ClockFailure)?;
        let grant = authorize_okx_write(guard, &notional, &fingerprint, now)?;
        validate_rwa_orders(
            self.rwa_guard.as_ref(),
            guard.scope,
            guard.policy,
            requests,
            clock,
        )?;

        let code = self.require_broker_code()?;
        let needs_spot = requests
            .iter()
            .any(|req| matches!(req.market_spec, OkxOrderMarketSpec::Spot { .. }));
        let spot_td_mode = maybe_resolve_spot_td_mode(
            &self.http_ctx(),
            needs_spot,
            guard.scope,
            measured_spot_config,
            self.spot_config_max_age_secs,
            clock,
            deadline,
        )
        .await?;
        let prepared =
            build_verified_batch_wire(requests, spot_td_mode, code, Some(&row_cl_ord_ids))?;
        let plan = ClaimedOrderPlan {
            guard,
            grant,
            prepared,
            fingerprint,
            notional,
            client_order_id: guard.intent_key.client_order_id(),
            claimed_at: now,
        };
        self.claim_and_dispatch_order(plan, ledger, clock, deadline)
            .await
    }

    /// Submits a simple cancel (`POST /api/v5/trade/cancel-order`) through the 2-stage gate.
    pub async fn cancel_order<L, C>(
        &self,
        guard: &OkxWriteGuard<'_>,
        request: &OkxCancelOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<OkxCancelSubmitOutcome, OkxOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        validate_okx_write_scope(guard.scope)?;
        validate_cancel_scope_product(guard.scope, &request.inst_id)?;
        validate_guard_identity(guard)?;
        let fingerprint = okx_cancel_fingerprint(guard.scope, request)?;
        let notional = zero_cancel_notional(guard.policy)?;
        let now = clock.now().map_err(|_| OkxOrderError::ClockFailure)?;
        let grant = authorize_okx_write(guard, &notional, &fingerprint, now)?;

        let body = serialize_and_verify_cancel_order(request)?;
        let client_order_id = request
            .cl_ord_id
            .clone()
            .unwrap_or_else(|| guard.intent_key.client_order_id());
        let attempt_id = match claim_okx_intent(
            ledger,
            guard,
            &fingerprint,
            &client_order_id,
            &notional,
            now,
        )
        .await?
        {
            OkxClaimSlot::Acquired(id) => id,
            OkxClaimSlot::Existing(record) => {
                return Ok(OkxCancelSubmitOutcome::AlreadyRecorded { record });
            }
        };
        let dispatch =
            dispatch_cancel_wire(&self.http_ctx(), grant, guard.scope, body, clock, deadline).await;
        let ctx = DispatchRecordCtx {
            intent_key: guard.intent_key,
            attempt_id,
            client_order_id,
            requested_qty: &notional.requested_qty,
            claimed_at: now,
        };
        Ok(finish_okx_cancel_dispatch(ledger, ctx, dispatch, clock).await)
    }

    async fn claim_and_dispatch_order<L, C>(
        &self,
        plan: ClaimedOrderPlan<'_>,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<OkxOrderSubmitOutcome, OkxOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        let attempt_id = match claim_okx_intent(
            ledger,
            plan.guard,
            &plan.fingerprint,
            &plan.client_order_id,
            &plan.notional,
            plan.claimed_at,
        )
        .await?
        {
            OkxClaimSlot::Acquired(id) => id,
            OkxClaimSlot::Existing(record) => {
                return Ok(OkxOrderSubmitOutcome::AlreadyRecorded { record });
            }
        };
        let dispatch = self
            .verify_and_dispatch_prepared_wire(
                plan.grant,
                plan.guard.scope,
                &plan.prepared,
                clock,
                deadline,
            )
            .await;
        let ctx = DispatchRecordCtx {
            intent_key: plan.guard.intent_key,
            attempt_id,
            client_order_id: plan.client_order_id,
            requested_qty: &plan.notional.requested_qty,
            claimed_at: plan.claimed_at,
        };
        Ok(finish_okx_order_dispatch(ledger, ctx, dispatch, clock).await)
    }

    fn http_ctx(&self) -> OkxHttpContext<'_> {
        OkxHttpContext {
            origin: &self.origin,
            auth: &self.auth,
            http: &self.http,
        }
    }

    fn require_broker_code(&self) -> Result<&str, OkxOrderError> {
        self.broker_code
            .as_ref()
            .map(OkxBrokerCode::as_str)
            .ok_or_else(|| OkxOrderError::pre_send_rejected("missing_okx_broker_code"))
    }
}
