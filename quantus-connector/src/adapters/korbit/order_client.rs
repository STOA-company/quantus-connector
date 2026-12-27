//! Guarded Korbit v2 spot order & cancel client (`POST /v2/orders` form body, `DELETE /v2/orders`).
use std::sync::atomic::{AtomicU64, Ordering};

use qb_http_client::Method;
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Currency, Qty,
};
use rust_decimal::Decimal;

use crate::{
    adapters::{
        korbit::{
            auth::{build_korbit_headers, sign_korbit_params},
            errors::unwrap_korbit_envelope,
            KorbitConfig,
        },
        krw_common::{
            auth::{unix_millis, validate_credentials, KrwCredentials},
            cancel_claim::{claim_krw_cancel, krw_cancel_remaining_qty},
            http::{format_target, KrwHttpTransport},
            idempotency::{is_valid_exchange_order_id, parse_canonical_spot_symbol},
            json::KrwJson,
            order::{
                KrwCancelOrderRequest, KrwCancelOutcome, KrwCancelSubmitOutcome,
                KrwNewOrderRequest, KrwOrderDispatchOutcome, KrwOrderError, KrwOrderSubmitOutcome,
            },
            order_gate::{
                authorize_krw_write, krw_cancel_fingerprint, krw_order_fingerprint,
                validate_guard_identity_parts, validate_krw_new_order, KrwWriteGuard,
                ValidatedKrwOrder,
            },
            order_ledger::{
                claim_krw_intent, finish_krw_cancel_dispatch, finish_krw_order_dispatch,
                verify_original_krw_order_in_ledger, wire_error_to_cancel_outcome,
                wire_error_to_order_outcome, KrwClaimSlot, KrwOrderFinishCtx,
            },
            KrwVenue,
        },
    },
    core::Mode,
    order::{ClaimRequest, OrderLedgerPort, OrderSide},
};

const ORDERS_PATH: &str = "/v2/orders";

/// Guarded single-shot Korbit v2 spot order/cancel client separated from [`crate::KorbitReadClient`].
pub struct KorbitOrderClient {
    transport: KrwHttpTransport,
    credentials: KrwCredentials,
    live_write_calls: AtomicU64,
}

impl KorbitOrderClient {
    /// Unconditionally enforces loopback/mock hosts (ignores `allow_approved_external_read_hosts`).
    pub fn new(config: KorbitConfig) -> Result<Self, KrwOrderError> {
        validate_credentials("korbit", &config.credentials).map_err(|e| {
            KrwOrderError::InvalidConfig {
                reason: e.to_string(),
            }
        })?;
        let transport =
            KrwHttpTransport::new_write_mock_only(KrwVenue::Korbit, &config.base_url, ORDERS_PATH)
                .map_err(|e| KrwOrderError::InvalidConfig {
                    reason: e.to_string(),
                })?;
        Ok(Self {
            transport,
            credentials: config.credentials,
            live_write_calls: AtomicU64::new(0),
        })
    }

    pub fn live_write_calls(&self) -> u64 {
        self.live_write_calls.load(Ordering::SeqCst)
    }

    pub async fn submit_order<L, C>(
        &self,
        guard: &KrwWriteGuard<'_>,
        request: &KrwNewOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwOrderSubmitOutcome, KrwOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        if guard.scope.mode == Mode::Live || guard.policy.mode == Mode::Live {
            return Err(KrwOrderError::policy_rejected("korbit_live_mode_forbidden"));
        }
        validate_guard_identity_parts(guard.scope, guard.intent_key)?;
        let validated = validate_krw_new_order(
            KrwVenue::Korbit,
            guard.intent_key,
            request,
            None,
            Decimal::new(1, 8),
            Decimal::new(5000, 0),
        )?;
        let fp = krw_order_fingerprint(guard.scope, guard.intent_key, request)?;
        let now = clock.now().map_err(|_| KrwOrderError::ClockFailure)?;
        let grant = authorize_krw_write(
            KrwVenue::Korbit,
            guard,
            validated.notional,
            &validated.currency,
            true,
            &fp,
            now,
        )?;
        grant.assert_bound(guard.scope)?;
        let requested_qty = Qty::parse(&validated.quantity.to_string())
            .map_err(|_| KrwOrderError::pre_send_rejected("invalid_order_quantity"))?;
        let attempt_id = match claim_krw_intent(
            ledger,
            guard,
            fp,
            validated.client_order_id.clone(),
            requested_qty.clone(),
            validated.currency.clone(),
            now,
        )
        .await?
        {
            KrwClaimSlot::Acquired(id) => id,
            KrwClaimSlot::Existing(rec) => {
                return Ok(KrwOrderSubmitOutcome::AlreadyRecorded { record: rec })
            }
        };
        let outcome = self
            .dispatch_create(guard.scope.mode, request.side, &validated, now, deadline)
            .await?;
        let ctx = KrwOrderFinishCtx {
            intent_key: guard.intent_key,
            attempt_id,
            client_order_id: validated.client_order_id,
            requested_qty: &requested_qty,
            fallback_at: now,
        };
        Ok(finish_krw_order_dispatch(ledger, ctx, outcome, clock).await)
    }

    async fn dispatch_create(
        &self,
        mode: Mode,
        side: OrderSide,
        validated: &ValidatedKrwOrder,
        now: UtcInstant,
        deadline: Deadline,
    ) -> Result<KrwOrderDispatchOutcome, KrwOrderError> {
        let native = validated.symbol.to_korbit_native();
        let side_s = match side {
            OrderSide::Buy => "buy",
            OrderSide::Sell => "sell",
        };
        let px_s = validated.price.to_string();
        let qty_s = validated.quantity.to_string();
        let params = [
            ("symbol", native.as_str()),
            ("side", side_s),
            ("orderType", "limit"),
            ("price", px_s.as_str()),
            ("qty", qty_s.as_str()),
            ("clientOrderId", validated.client_order_id.as_str()),
        ];
        let ts_ms = unix_millis(now).map_err(|_| KrwOrderError::ClockFailure)?;
        let form_body = sign_korbit_params(self.credentials.api_secret.expose(), &params, ts_ms)
            .map_err(|e| KrwOrderError::InvalidConfig {
                reason: e.to_string(),
            })?;
        let headers = build_korbit_headers(&self.credentials, true).map_err(|e| {
            KrwOrderError::InvalidConfig {
                reason: e.to_string(),
            }
        })?;
        Ok(
            match self
                .transport
                .send_write(
                    mode,
                    Method::POST,
                    ORDERS_PATH,
                    headers,
                    form_body.into_bytes(),
                    deadline,
                )
                .await
            {
                Ok(Ok(resp)) => {
                    match unwrap_korbit_envelope(resp.status, &resp.headers, &resp.body, true) {
                        Ok(data) => parse_korbit_create_ack(&data, &validated.client_order_id),
                        Err(err) => wire_error_to_order_outcome(*err),
                    }
                }
                Ok(Err(err)) => wire_error_to_order_outcome(err),
                Err(err) => KrwOrderDispatchOutcome::Unknown {
                    reason: err.to_string(),
                    wire_error: None,
                },
            },
        )
    }

    pub async fn cancel_order<L, C>(
        &self,
        guard: &KrwWriteGuard<'_>,
        request: &KrwCancelOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwCancelSubmitOutcome, KrwOrderError>
    where
        L: crate::CancelLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        if guard.scope.mode == Mode::Live || guard.policy.mode == Mode::Live {
            return Err(KrwOrderError::policy_rejected("korbit_live_mode_forbidden"));
        }
        validate_guard_identity_parts(guard.scope, guard.intent_key)?;
        let symbol = parse_canonical_spot_symbol(&request.symbol)
            .map_err(KrwOrderError::pre_send_rejected)?;
        if !is_valid_exchange_order_id(&request.order_id) {
            return Err(KrwOrderError::pre_send_rejected(
                "invalid_korbit_cancel_order_id",
            ));
        }
        let parent =
            verify_original_krw_order_in_ledger(ledger, guard.scope, request, &symbol.canonical)
                .await?;
        let fp = krw_cancel_fingerprint(guard.scope, guard.intent_key, request)?;
        let now = clock.now().map_err(|_| KrwOrderError::ClockFailure)?;
        let quote_ccy = Currency::new(symbol.quote.clone())
            .map_err(|_| KrwOrderError::pre_send_rejected("invalid_quote_currency"))?;
        let grant = authorize_krw_write(
            KrwVenue::Korbit,
            guard,
            Decimal::ZERO,
            &quote_ccy,
            false,
            &fp,
            now,
        )?;
        grant.assert_bound(guard.scope)?;
        let cancel_cid = guard.intent_key.client_order_id();
        let requested_qty = krw_cancel_remaining_qty(guard, request, &parent, &symbol.canonical)?;
        let claim = ClaimRequest {
            intent_key: guard.intent_key.clone(),
            fingerprint: fp,
            client_order_id: cancel_cid.clone(),
            requested_qty,
            order_currency: quote_ccy,
            generation: guard.policy.generation,
            claimed_at: now,
        };
        let attempt_id = match claim_krw_cancel(ledger, guard, request, claim).await? {
            KrwClaimSlot::Acquired(id) => id,
            KrwClaimSlot::Existing(rec) => {
                return Ok(KrwCancelSubmitOutcome::AlreadyRecorded { record: rec })
            }
        };
        let native = symbol.to_korbit_native();
        let outcome = self
            .dispatch_cancel(guard.scope.mode, &native, request, now, deadline)
            .await?;
        Ok(finish_krw_cancel_dispatch(
            ledger,
            guard.intent_key,
            attempt_id,
            cancel_cid,
            now,
            outcome,
            clock,
        )
        .await)
    }

    async fn dispatch_cancel(
        &self,
        mode: Mode,
        native: &str,
        request: &KrwCancelOrderRequest,
        now: UtcInstant,
        deadline: Deadline,
    ) -> Result<KrwCancelOutcome, KrwOrderError> {
        let params = [("symbol", native), ("orderId", request.order_id.as_str())];
        let ts_ms = unix_millis(now).map_err(|_| KrwOrderError::ClockFailure)?;
        let query = sign_korbit_params(self.credentials.api_secret.expose(), &params, ts_ms)
            .map_err(|e| KrwOrderError::InvalidConfig {
                reason: e.to_string(),
            })?;
        let headers = build_korbit_headers(&self.credentials, false).map_err(|e| {
            KrwOrderError::InvalidConfig {
                reason: e.to_string(),
            }
        })?;
        let target = format_target(ORDERS_PATH, &query);
        Ok(
            match self
                .transport
                .send_write(mode, Method::DELETE, &target, headers, Vec::new(), deadline)
                .await
            {
                Ok(Ok(resp)) => {
                    match unwrap_korbit_envelope(resp.status, &resp.headers, &resp.body, false) {
                        Ok(_) => KrwCancelOutcome::CancelPendingReconcile {
                            order_id: request.order_id.clone(),
                            client_order_id: request.client_order_id.clone(),
                        },
                        Err(err) => wire_error_to_cancel_outcome(*err),
                    }
                }
                Ok(Err(err)) => wire_error_to_cancel_outcome(err),
                Err(err) => KrwCancelOutcome::Unknown {
                    reason: err.to_string(),
                    wire_error: None,
                },
            },
        )
    }
}

fn parse_korbit_create_ack(data: &KrwJson, sent_cid: &str) -> KrwOrderDispatchOutcome {
    let Some(order_id) = data
        .get("orderId")
        .and_then(KrwJson::as_scalar_str)
        .filter(|s| !s.is_empty())
    else {
        return KrwOrderDispatchOutcome::Unknown {
            reason: "korbit_create_missing_order_id".to_owned(),
            wire_error: None,
        };
    };
    if data
        .get("clientOrderId")
        .and_then(KrwJson::as_str)
        .is_some_and(|echoed| !echoed.is_empty() && echoed != sent_cid)
    {
        return KrwOrderDispatchOutcome::Unknown {
            reason: "korbit_create_client_order_id_mismatch".to_owned(),
            wire_error: None,
        };
    }
    KrwOrderDispatchOutcome::Accepted {
        order_id: order_id.to_owned(),
        client_order_id: sent_cid.to_owned(),
    }
}
