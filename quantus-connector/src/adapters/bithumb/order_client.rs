//! Guarded Bithumb v2 spot order & cancel client (`POST /v2/orders`, `DELETE /v2/order`).
use std::sync::atomic::{AtomicU64, Ordering};

use qb_http_client::Method;
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Currency, Qty,
};
use rust_decimal::Decimal;

use crate::{
    adapters::{
        bithumb::{
            auth::build_bithumb_auth_headers, bithumb_krw_tick_ladder,
            errors::unwrap_bithumb_response, BithumbConfig,
        },
        krw_common::{
            auth::{
                next_nonce, unix_millis, url_encode_params, validate_credentials, JwtAlg,
                KrwCredentials,
            },
            cancel_claim::{claim_krw_cancel, krw_cancel_remaining_qty},
            http::{format_target, KrwHttpTransport},
            idempotency::{is_valid_exchange_order_id, parse_canonical_spot_symbol},
            json::{serialize_ordered_string_object, KrwJson},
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
            tick::KrwTickLadder,
            KrwVenue,
        },
    },
    core::Mode,
    order::{ClaimRequest, OrderLedgerPort, OrderSide},
};

const CREATE_ORDER_PATH: &str = "/v2/orders";
const CANCEL_ORDER_PATH: &str = "/v2/order";

/// Guarded single-shot Bithumb v2 spot order/cancel client separated from [`crate::BithumbReadClient`].
pub struct BithumbOrderClient {
    transport: KrwHttpTransport,
    credentials: KrwCredentials,
    jwt_alg: JwtAlg,
    default_krw_ladder: KrwTickLadder,
    nonce_seq: AtomicU64,
    live_write_calls: AtomicU64,
}

impl BithumbOrderClient {
    /// Unconditionally enforces loopback/mock hosts (ignores `allow_approved_external_read_hosts`).
    pub fn new(config: BithumbConfig) -> Result<Self, KrwOrderError> {
        validate_credentials("bithumb", &config.credentials).map_err(|e| {
            KrwOrderError::InvalidConfig {
                reason: e.to_string(),
            }
        })?;
        let transport = KrwHttpTransport::new_write_mock_only(
            KrwVenue::Bithumb,
            &config.base_url,
            CREATE_ORDER_PATH,
        )
        .map_err(|e| KrwOrderError::InvalidConfig {
            reason: e.to_string(),
        })?;
        let default_krw_ladder =
            bithumb_krw_tick_ladder().map_err(|e| KrwOrderError::InvalidConfig {
                reason: e.to_string(),
            })?;
        Ok(Self {
            transport,
            credentials: config.credentials,
            jwt_alg: config.jwt_alg,
            default_krw_ladder,
            nonce_seq: AtomicU64::new(1),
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
            return Err(KrwOrderError::policy_rejected(
                "bithumb_live_mode_forbidden",
            ));
        }
        validate_guard_identity_parts(guard.scope, guard.intent_key)?;
        let validated = validate_krw_new_order(
            KrwVenue::Bithumb,
            guard.intent_key,
            request,
            Some(&self.default_krw_ladder),
            Decimal::new(1, 8),
            Decimal::new(5000, 0),
        )?;
        let fp = krw_order_fingerprint(guard.scope, guard.intent_key, request)?;
        let now = clock.now().map_err(|_| KrwOrderError::ClockFailure)?;
        let grant = authorize_krw_write(
            KrwVenue::Bithumb,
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
        let native = validated.symbol.to_krw_v1_native();
        let side_s = match side {
            OrderSide::Buy => "bid",
            OrderSide::Sell => "ask",
        };
        let vol_s = validated.quantity.to_string();
        let px_s = validated.price.to_string();
        let pairs = [
            ("market", native.as_str()),
            ("side", side_s),
            ("order_type", "limit"),
            ("volume", vol_s.as_str()),
            ("price", px_s.as_str()),
            ("client_order_id", validated.client_order_id.as_str()),
        ];
        let body =
            serialize_ordered_string_object(&pairs).map_err(KrwOrderError::pre_send_rejected)?;
        let nonce = next_nonce(&self.nonce_seq, now);
        let ts_ms = unix_millis(now).map_err(|_| KrwOrderError::ClockFailure)?;
        let headers = build_bithumb_auth_headers(
            &self.credentials,
            self.jwt_alg,
            &nonce,
            ts_ms,
            &pairs,
            true,
        )
        .map_err(|e| KrwOrderError::InvalidConfig {
            reason: e.to_string(),
        })?;
        Ok(
            match self
                .transport
                .send_write(
                    mode,
                    Method::POST,
                    CREATE_ORDER_PATH,
                    headers,
                    body.into_bytes(),
                    deadline,
                )
                .await
            {
                Ok(Ok(resp)) => {
                    match unwrap_bithumb_response(resp.status, &resp.headers, &resp.body, true) {
                        Ok(json) => parse_bithumb_create_ack(&json, &validated.client_order_id),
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
            return Err(KrwOrderError::policy_rejected(
                "bithumb_live_mode_forbidden",
            ));
        }
        validate_guard_identity_parts(guard.scope, guard.intent_key)?;
        let symbol = parse_canonical_spot_symbol(&request.symbol)
            .map_err(KrwOrderError::pre_send_rejected)?;
        if !is_valid_exchange_order_id(&request.order_id) {
            return Err(KrwOrderError::pre_send_rejected(
                "invalid_bithumb_cancel_order_id",
            ));
        }
        let parent =
            verify_original_krw_order_in_ledger(ledger, guard.scope, request, &symbol.canonical)
                .await?;
        let fp = krw_cancel_fingerprint(guard.scope, guard.intent_key, request)?;
        let now = clock.now().map_err(|_| KrwOrderError::ClockFailure)?;
        let quote_ccy = Currency::new(symbol.quote)
            .map_err(|_| KrwOrderError::pre_send_rejected("invalid_quote_currency"))?;
        let grant = authorize_krw_write(
            KrwVenue::Bithumb,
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
        let outcome = self
            .dispatch_cancel(guard.scope.mode, &request.order_id, now, deadline)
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
        order_id: &str,
        now: UtcInstant,
        deadline: Deadline,
    ) -> Result<KrwCancelOutcome, KrwOrderError> {
        let params = [("order_id", order_id)];
        let nonce = next_nonce(&self.nonce_seq, now);
        let ts_ms = unix_millis(now).map_err(|_| KrwOrderError::ClockFailure)?;
        let headers = build_bithumb_auth_headers(
            &self.credentials,
            self.jwt_alg,
            &nonce,
            ts_ms,
            &params,
            false,
        )
        .map_err(|e| KrwOrderError::InvalidConfig {
            reason: e.to_string(),
        })?;
        let target = format_target(CANCEL_ORDER_PATH, &url_encode_params(&params));
        Ok(
            match self
                .transport
                .send_write(mode, Method::DELETE, &target, headers, Vec::new(), deadline)
                .await
            {
                Ok(Ok(resp)) => {
                    match unwrap_bithumb_response(resp.status, &resp.headers, &resp.body, false) {
                        Ok(json) => parse_bithumb_cancel_ack(&json, order_id),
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

fn parse_bithumb_create_ack(json: &KrwJson, sent_cid: &str) -> KrwOrderDispatchOutcome {
    let Some(order_id) = json
        .get("order_id")
        .or_else(|| json.get("uuid"))
        .and_then(KrwJson::as_scalar_str)
        .filter(|s| !s.is_empty())
    else {
        return KrwOrderDispatchOutcome::Unknown {
            reason: "bithumb_create_missing_order_id".to_owned(),
            wire_error: None,
        };
    };
    let echoed = json
        .get("client_order_id")
        .and_then(KrwJson::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or(sent_cid);
    if echoed != sent_cid {
        return KrwOrderDispatchOutcome::Unknown {
            reason: "bithumb_create_client_order_id_mismatch".to_owned(),
            wire_error: None,
        };
    }
    KrwOrderDispatchOutcome::Accepted {
        order_id: order_id.to_owned(),
        client_order_id: echoed.to_owned(),
    }
}

fn parse_bithumb_cancel_ack(json: &KrwJson, expected_id: &str) -> KrwCancelOutcome {
    let Some(order_id) = json
        .get("order_id")
        .or_else(|| json.get("uuid"))
        .and_then(KrwJson::as_scalar_str)
        .filter(|s| !s.is_empty())
    else {
        return KrwCancelOutcome::Unknown {
            reason: "bithumb_cancel_missing_order_id".to_owned(),
            wire_error: None,
        };
    };
    if order_id != expected_id {
        return KrwCancelOutcome::Unknown {
            reason: "bithumb_cancel_order_id_mismatch".to_owned(),
            wire_error: None,
        };
    }
    let cid = json
        .get("client_order_id")
        .and_then(KrwJson::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    KrwCancelOutcome::CancelPendingReconcile {
        order_id: order_id.to_owned(),
        client_order_id: cid,
    }
}
