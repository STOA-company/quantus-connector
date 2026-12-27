//! Real-time `OAuthConnectionState`-gated OKX order dispatcher.
mod auth;

use std::fmt;

use qb_http_client::NoRetry;
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::{
        okx::{OkxAccountConfig, DEFAULT_OKX_SPOT_CONFIG_MAX_AGE_SECS},
        okx_auth::OkxBrokerCode,
        okx_oauth::OkxOAuthStorePort,
        okx_oauth_client::OkxOAuthManager,
        okx_order::{
            OkxCancelOrderRequest, OkxCancelSubmitOutcome, OkxNewOrderRequest, OkxOrderError,
            OkxOrderMarketSpec, OkxOrderSubmitOutcome,
        },
        okx_order_fingerprint::{
            compute_order_notional, okx_batch_fingerprint, okx_cancel_fingerprint,
            okx_order_fingerprint, zero_cancel_notional,
        },
        okx_order_gate::{
            authorize_okx_write, validate_cancel_scope_product, validate_guard_identity,
            validate_okx_write_scope, validate_order_scope_product, OkxWriteGuard,
        },
        okx_order_http::{
            claim_and_dispatch_with_http, dispatch_cancel_wire, maybe_resolve_spot_td_mode,
            ClaimedOrderPlan, OkxHttpContext,
        },
        okx_order_ledger::{
            claim_okx_intent, finish_okx_cancel_dispatch, DispatchRecordCtx, OkxClaimSlot,
        },
        okx_order_oauth::auth::{authorize_live_oauth_profile, build_verified_order_wire},
        okx_order_rwa::{check_rwa_symbol_confusion, validate_rwa_orders, OkxRwaGuard},
        okx_order_wire::{
            resolve_batch_cl_ord_ids, serialize_and_verify_cancel_order,
            validate_batch_homogeneity, OKX_SINGLE_ORDER_PATH,
        },
    },
    core::normalize_origin,
    order::OrderLedgerPort,
    rwa::RwaRegistry,
};

/// Per-call live OAuth session reference and deadline passed to [`OkxOAuthOrderGate`].
pub struct OkxOAuthOrderBinding<'a, S: OkxOAuthStorePort + ?Sized> {
    pub connection_id: &'a str,
    pub manager: &'a OkxOAuthManager,
    pub store: &'a S,
    pub deadline: Deadline,
}

struct OAuthOrderSubmission<'a> {
    requests: &'a [OkxNewOrderRequest],
    batch_cl_ord_ids: Option<Vec<String>>,
    client_order_id: String,
    measured_spot_config: Option<&'a Observed<OkxAccountConfig>>,
}

/// Real-time OAuth-gated OKX order client that never caches static Bearer tokens.
///
/// Every write verifies policy, approval, optional RWA rules, and strict OAuth account/mode
/// binding via [`OkxOAuthManager::authorize_order_credentials_for_scope`] before any OKX HTTP
/// request and before `OrderLedgerPort::claim_sending`.
pub struct OkxOAuthOrderGate {
    origin: String,
    broker_code: OkxBrokerCode,
    spot_config_max_age_secs: i64,
    rwa_guard: Option<OkxRwaGuard>,
    http: NoRetry,
}

impl fmt::Debug for OkxOAuthOrderGate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OkxOAuthOrderGate")
            .field("origin", &self.origin)
            .field("broker_code", &self.broker_code)
            .field("spot_config_max_age_secs", &self.spot_config_max_age_secs)
            .field("rwa_guard_configured", &self.rwa_guard.is_some())
            .finish()
    }
}

impl OkxOAuthOrderGate {
    /// Builds an OAuth-gated OKX order client restricted to loopback and mock hosts.
    pub fn new(
        base_url: impl Into<String>,
        broker_code: OkxBrokerCode,
    ) -> Result<Self, OkxOrderError> {
        let raw_url = base_url.into();
        let origin = normalize_origin(&raw_url, OKX_SINGLE_ORDER_PATH).map_err(|_| {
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
            broker_code,
            spot_config_max_age_secs: DEFAULT_OKX_SPOT_CONFIG_MAX_AGE_SECS,
            rwa_guard: None,
            http,
        })
    }

    /// Configures maximum allowed age (positive seconds) for caller-provided `OkxAccountConfig`.
    pub fn with_spot_config_max_age_secs(mut self, secs: i64) -> Result<Self, OkxOrderError> {
        if secs <= 0 {
            return Err(OkxOrderError::InvalidConfig {
                reason: "invalid_okx_spot_config_max_age_secs".to_owned(),
            });
        }
        self.spot_config_max_age_secs = secs;
        Ok(self)
    }

    /// Attaches a canonical [`RwaRegistry`] guard enforced before OAuth, HTTP, and ledger claim.
    pub fn with_rwa_guard(
        mut self,
        registry: RwaRegistry,
        max_age_secs: i64,
    ) -> Result<Self, OkxOrderError> {
        self.rwa_guard = Some(OkxRwaGuard::new(registry, max_age_secs)?);
        Ok(self)
    }

    /// Submits a single OKX order after verifying policy, approval, RWA, and live OAuth binding.
    pub async fn submit_order<S, L, C>(
        &self,
        binding: &OkxOAuthOrderBinding<'_, S>,
        guard: &OkxWriteGuard<'_>,
        request: &OkxNewOrderRequest,
        measured_spot_config: Option<&Observed<OkxAccountConfig>>,
        ledger: &L,
        clock: &C,
    ) -> Result<OkxOrderSubmitOutcome, OkxOrderError>
    where
        S: OkxOAuthStorePort + ?Sized,
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        let rows = std::slice::from_ref(request);
        let client_order_id = request
            .cl_ord_id
            .clone()
            .unwrap_or_else(|| guard.intent_key.client_order_id());
        let sub = OAuthOrderSubmission {
            requests: rows,
            batch_cl_ord_ids: None,
            client_order_id,
            measured_spot_config,
        };
        self.submit_rows(binding, guard, sub, ledger, clock).await
    }

    /// Submits a homogeneous OKX batch order after verifying policy, approval, RWA, and OAuth binding.
    pub async fn submit_batch_orders<S, L, C>(
        &self,
        binding: &OkxOAuthOrderBinding<'_, S>,
        guard: &OkxWriteGuard<'_>,
        requests: &[OkxNewOrderRequest],
        measured_spot_config: Option<&Observed<OkxAccountConfig>>,
        ledger: &L,
        clock: &C,
    ) -> Result<OkxOrderSubmitOutcome, OkxOrderError>
    where
        S: OkxOAuthStorePort + ?Sized,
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
        let sub = OAuthOrderSubmission {
            requests,
            batch_cl_ord_ids: Some(row_cl_ord_ids),
            client_order_id: guard.intent_key.client_order_id(),
            measured_spot_config,
        };
        self.submit_rows(binding, guard, sub, ledger, clock).await
    }

    async fn submit_rows<S, L, C>(
        &self,
        binding: &OkxOAuthOrderBinding<'_, S>,
        guard: &OkxWriteGuard<'_>,
        sub: OAuthOrderSubmission<'_>,
        ledger: &L,
        clock: &C,
    ) -> Result<OkxOrderSubmitOutcome, OkxOrderError>
    where
        S: OkxOAuthStorePort + ?Sized,
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        let OAuthOrderSubmission {
            requests,
            batch_cl_ord_ids,
            client_order_id,
            measured_spot_config,
        } = sub;
        validate_okx_write_scope(guard.scope)?;
        for req in requests {
            validate_order_scope_product(guard.scope, &req.market_spec)?;
        }
        validate_guard_identity(guard)?;
        check_rwa_symbol_confusion(self.rwa_guard.as_ref(), guard.scope, requests)?;
        let fingerprint = match (&batch_cl_ord_ids, requests) {
            (None, [single]) => okx_order_fingerprint(guard.scope, single)?,
            _ => okx_batch_fingerprint(guard.scope, requests)?,
        };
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
        let live_auth = authorize_live_oauth_profile(binding, guard.scope, clock).await?;
        let http_ctx = OkxHttpContext {
            origin: &self.origin,
            auth: &live_auth,
            http: &self.http,
        };
        let needs_spot = requests
            .iter()
            .any(|req| matches!(req.market_spec, OkxOrderMarketSpec::Spot { .. }));
        let spot_td_mode = maybe_resolve_spot_td_mode(
            &http_ctx,
            needs_spot,
            guard.scope,
            measured_spot_config,
            self.spot_config_max_age_secs,
            clock,
            binding.deadline,
        )
        .await?;
        let prepared = build_verified_order_wire(
            requests,
            batch_cl_ord_ids.as_deref(),
            &client_order_id,
            spot_td_mode,
            self.broker_code.as_str(),
        )?;
        let plan = ClaimedOrderPlan {
            guard,
            grant,
            prepared,
            fingerprint,
            notional,
            client_order_id,
            claimed_at: now,
        };
        claim_and_dispatch_with_http(
            &http_ctx,
            self.broker_code.as_str(),
            plan,
            ledger,
            clock,
            binding.deadline,
        )
        .await
    }

    /// Submits a simple OKX cancel after verifying policy, approval, and live OAuth binding.
    pub async fn cancel_order<S, L, C>(
        &self,
        binding: &OkxOAuthOrderBinding<'_, S>,
        guard: &OkxWriteGuard<'_>,
        request: &OkxCancelOrderRequest,
        ledger: &L,
        clock: &C,
    ) -> Result<OkxCancelSubmitOutcome, OkxOrderError>
    where
        S: OkxOAuthStorePort + ?Sized,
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

        let live_auth = authorize_live_oauth_profile(binding, guard.scope, clock).await?;
        let http_ctx = OkxHttpContext {
            origin: &self.origin,
            auth: &live_auth,
            http: &self.http,
        };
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
            dispatch_cancel_wire(&http_ctx, grant, guard.scope, body, clock, binding.deadline)
                .await;
        let ctx = DispatchRecordCtx {
            intent_key: guard.intent_key,
            attempt_id,
            client_order_id,
            requested_qty: &notional.requested_qty,
            claimed_at: now,
        };
        Ok(finish_okx_cancel_dispatch(ledger, ctx, dispatch, clock).await)
    }
}
