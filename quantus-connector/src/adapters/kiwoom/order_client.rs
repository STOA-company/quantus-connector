//! Guarded Kiwoom limit-order and single-cancel client (`CanonicalRest` only, 0 fallback, 0 retries).
use std::fmt;

use qb_types::time::{Clock, Deadline};
use serde_json::json;

use crate::{
    adapters::kiwoom::{
        env::{require_mock_env_for_write, validate_kiwoom_write_scope},
        errors::KiwoomOrderError,
        http::KiwoomTransport,
        order::{
            KiwoomCancelOrderRequest, KiwoomCancelSubmitOutcome, KiwoomNewOrderRequest,
            KiwoomOrderSubmitOutcome,
        },
        order_cancel::execute_cancel_order,
        order_fingerprint::{
            kiwoom_order_fingerprint, validate_order_economics, ValidatedOrderEconomics,
        },
        order_gate::{
            authorize_kiwoom_write, claim_kiwoom_intent, validate_kiwoom_guard_identity,
            KiwoomClaimSlot, KiwoomWriteGuard,
        },
        order_wire::{
            dispatch_order_post, record_order_outcome, OrderDispatchCtx, PreparedOrderPost,
        },
        types::{CanonicalWriteRoute, KiwoomConfig, KiwoomWriteProfile},
    },
    core::Market,
    order::OrderLedgerPort,
};

/// Dedicated Kiwoom single-POST limit-order and single-cancel client separated from `Broker<ReadOnly>`.
///
/// Public write methods cannot be called without a [`KiwoomWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{KiwoomNewOrderRequest, KiwoomOrderClient, Scope};
/// async fn unguarded_kiwoom_submit(
///     client: &KiwoomOrderClient, scope: &Scope, req: &KiwoomNewOrderRequest,
///     clock: &FixedClock, deadline: Deadline,
/// ) {
///     let _ = client.submit_order(scope, req, clock, deadline).await;
/// }
/// ```
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{KiwoomCancelOrderRequest, KiwoomOrderClient, Scope};
/// async fn unguarded_kiwoom_cancel(
///     client: &KiwoomOrderClient, scope: &Scope, req: &KiwoomCancelOrderRequest,
///     clock: &FixedClock, deadline: Deadline,
/// ) {
///     let _ = client.cancel_order(scope, req, clock, deadline).await;
/// }
/// ```
pub struct KiwoomOrderClient {
    transport: KiwoomTransport,
    write_profile: KiwoomWriteProfile,
}

impl fmt::Debug for KiwoomOrderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KiwoomOrderClient")
            .field("env", &self.transport.env.as_wire_str())
            .field("origin", &self.transport.origin)
            .field("us_venue", &self.transport.us_venue)
            .field("write_profile", &self.write_profile)
            .finish()
    }
}

impl KiwoomOrderClient {
    /// Builds a guarded Kiwoom order client (blocks `KiwoomEnv::Prod`, non-allowlisted origins,
    /// and credentials missing `expires_dt`).
    pub fn new(config: KiwoomConfig) -> Result<Self, KiwoomOrderError> {
        let raw_origin = config
            .base_url
            .as_deref()
            .unwrap_or_else(|| config.env.base_url());
        require_mock_env_for_write(config.env, raw_origin)?;
        let write_profile = config.write_profile;
        let transport = KiwoomTransport::new_for_write(config)?;
        Ok(Self {
            transport,
            write_profile,
        })
    }

    pub fn write_profile(&self) -> KiwoomWriteProfile {
        self.write_profile
    }

    /// Submits a single KR (`kt10000`/`kt10001`) or US (`ust20000`/`ust20001`) limit order through
    /// the mandatory 5-layer mock guard, `CanonicalRest` profile check, double-evidence gate,
    /// and atomic `OrderLedgerPort::claim_sending` before at most one `NoRetry::send` POST.
    pub async fn submit_order<L, C>(
        &self,
        guard: &KiwoomWriteGuard<'_>,
        request: &KiwoomNewOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KiwoomOrderSubmitOutcome, KiwoomOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        self.transport.require_mock_for_write()?;
        validate_kiwoom_write_scope(guard.scope)?;
        let route = CanonicalWriteRoute::from_profile(self.write_profile)?;

        let econ = validate_order_economics(guard.scope, request, self.transport.us_venue)?;
        validate_kiwoom_guard_identity(guard, &econ.norm_symbol, Some(request.side))?;
        let now = clock.now().map_err(|_| KiwoomOrderError::ClockFailure)?;
        if let Err(reason) = self.transport.check_token_valid(now) {
            return Err(KiwoomOrderError::pre_send_rejected(reason));
        }

        let fingerprint = kiwoom_order_fingerprint(guard.scope, guard.intent_key, request)?;
        let grant = authorize_kiwoom_write(
            guard,
            route,
            econ.notional,
            &econ.currency,
            &fingerprint,
            now,
        )?;
        let prepared = prepare_order_post(grant.route, guard.scope.market, request, &econ)?;

        let client_order_id = guard.intent_key.client_order_id();
        let attempt_id = match claim_kiwoom_intent(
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
            KiwoomClaimSlot::Acquired(id) => id,
            KiwoomClaimSlot::Existing(record) => {
                return Ok(KiwoomOrderSubmitOutcome::AlreadyRecorded { record });
            }
        };

        let ctx = OrderDispatchCtx {
            scope: guard.scope,
            request,
            econ: &econ,
            prepared,
            send_now: now,
        };
        let outcome = dispatch_order_post(&self.transport, grant, ctx, clock, deadline).await;
        Ok(record_order_outcome(
            ledger,
            guard,
            attempt_id,
            client_order_id,
            outcome,
            now,
            clock,
        )
        .await)
    }

    /// Submits a single KR (`kt10003`) or US (`ust20003`) cancel after double-evidence verification,
    /// ledger original-order pre-check, US full-remaining verification (`ust21050`), and atomic claim.
    pub async fn cancel_order<L, C>(
        &self,
        guard: &KiwoomWriteGuard<'_>,
        request: &KiwoomCancelOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KiwoomCancelSubmitOutcome, KiwoomOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        execute_cancel_order(
            &self.transport,
            self.write_profile,
            guard,
            request,
            &super::cancel_journal::Standalone(ledger),
            clock,
            deadline,
        )
        .await
    }

    /// Atomically link the cancellation claim and its receipt to the accepted parent.
    /// An ACK remains pending until the matching broker history row is reconciled.
    pub async fn cancel_order_linked<L, C>(
        &self,
        guard: &KiwoomWriteGuard<'_>,
        request: &KiwoomCancelOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KiwoomCancelSubmitOutcome, KiwoomOrderError>
    where
        L: crate::CancelLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        execute_cancel_order(
            &self.transport,
            self.write_profile,
            guard,
            request,
            &super::cancel_journal::Linked(ledger),
            clock,
            deadline,
        )
        .await
    }
}

fn prepare_order_post(
    route: CanonicalWriteRoute,
    market: Market,
    request: &KiwoomNewOrderRequest,
    econ: &ValidatedOrderEconomics,
) -> Result<PreparedOrderPost, KiwoomOrderError> {
    match market {
        Market::Kr => {
            let payload = json!({
                "dmst_stex_tp": "KRX",
                "stk_cd": econ.norm_symbol,
                "ord_qty": econ.qty_u64.to_string(),
                "ord_uv": econ.price_wire,
                "trde_tp": "0",
            });
            let body = serde_json::to_vec(&payload)
                .map_err(|_| KiwoomOrderError::invalid_config("kiwoom_order_serialize_failed"))?;
            Ok(PreparedOrderPost {
                path: route.kr_order_path(),
                api_id: route.kr_order_tr(request.side),
                body,
            })
        }
        Market::Us => {
            let venue = econ
                .us_venue
                .ok_or_else(|| KiwoomOrderError::pre_send_rejected("kiwoom_us_venue_required"))?;
            let payload = json!({
                "stex_tp": venue.as_stex_tp(),
                "stk_cd": econ.norm_symbol,
                "ord_qty": econ.qty_u64.to_string(),
                "ord_uv": econ.price_wire,
                "trde_tp": "00",
            });
            let body = serde_json::to_vec(&payload)
                .map_err(|_| KiwoomOrderError::invalid_config("kiwoom_order_serialize_failed"))?;
            Ok(PreparedOrderPost {
                path: route.us_order_path(),
                api_id: route.us_order_tr(request.side),
                body,
            })
        }
        Market::Crypto => Err(KiwoomOrderError::pre_send_rejected("unsupported_market")),
    }
}
