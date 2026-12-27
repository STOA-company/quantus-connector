//! Linear Classic V2 TP/SL protection, margin-mode, and leverage write methods on [`BitgetOrderClient`].
use qb_types::{
    time::{Clock, Deadline},
    Currency, Qty,
};

use crate::{
    adapters::bitget::{
        order::{
            BitgetAccountSettingOutcome, BitgetAlgoDispatchOutcome, BitgetAlgoSubmitOutcome,
            BitgetAttachedExitRequest, BitgetCancelAlgoOrderRequest, BitgetCancelAlgoOutcome,
            BitgetCancelAlgoSubmitOutcome, BitgetOrderError, BitgetSetLeverageRequest,
            BitgetSetMarginModeRequest,
        },
        order_algo::{
            check_current_margin_mode, parse_account_setting_response, parse_cancel_plan_response,
            parse_place_tpsl_response, resolve_exit_client_oid, serialize_cancel_plan,
            serialize_place_tpsl, serialize_set_leverage, serialize_set_margin_mode,
            BITGET_MIX_CANCEL_PLAN_PATH, BITGET_MIX_PLACE_TPSL_PATH, BITGET_MIX_SET_LEVERAGE_PATH,
            BITGET_MIX_SET_MARGIN_MODE_PATH,
        },
        order_client::BitgetOrderClient,
        order_fingerprint::{
            bitget_attached_exit_fingerprint, bitget_cancel_algo_fingerprint,
            bitget_leverage_fingerprint, bitget_margin_mode_fingerprint, map_connector_error,
            map_gate_error, zero_notional, BitgetNotionalSummary,
        },
        order_gate::{
            authorize_bitget_write, validate_bitget_guard_identity, validate_bitget_write_scope,
            verify_bitget_token_binding, BitgetWriteGuard,
        },
        order_ledger::{
            claim_bitget_intent, finish_algo_dispatch, finish_cancel_algo_dispatch,
            verify_original_algo_in_ledger, verify_parent_order_for_exit, BitgetClaimSlot,
            BitgetDispatchRecordCtx,
        },
        read::fetch_bitget_leverage,
        types::{
            bitget_format_plain_decimal, bitget_is_valid_client_oid, parse_bitget_symbol,
            BitgetMarginMode, BitgetOrderUnit, ParsedBitgetSymbol,
        },
    },
    core::{is_safe_identifier, Mode, Product, Scope},
    order::OrderLedgerPort,
};

struct AccountSettingPost<'a> {
    path: &'a str,
    raw_json: String,
    canonical: &'a str,
    expected_margin_mode: BitgetMarginMode,
}

impl BitgetOrderClient {
    /// Submits a Linear Classic V2 protective TP/SL exit (`place-tpsl-order`).
    pub async fn submit_attached_exit<L, C>(
        &self,
        guard: &BitgetWriteGuard<'_>,
        request: &BitgetAttachedExitRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BitgetAlgoSubmitOutcome, BitgetOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        validate_linear_classic_write(
            guard.scope,
            self.transport.is_uta(),
            "bitget_uta_attached_exits_unsupported",
        )?;
        let parsed = parse_bitget_symbol(Product::Linear, self.transport.demo, &request.symbol)
            .map_err(map_connector_error)?;
        validate_exit_basics(guard, request, &parsed.canonical)?;
        let effective_cid = resolve_exit_client_oid(request)?;
        let notional = compute_exit_notional(&parsed, request)?;
        let fingerprint = bitget_attached_exit_fingerprint(guard.scope, request)?;
        let now = clock.now().map_err(|_| BitgetOrderError::ClockFailure)?;
        let grant = authorize_bitget_write(guard, &notional, &fingerprint, now)?;
        let known_priors =
            self.known_exit_keys_for(&request.parent_intent_key, request.exit_kind)?;
        verify_parent_order_for_exit(
            ledger,
            guard.scope,
            guard.intent_key,
            request,
            &known_priors,
            &parsed.canonical,
        )
        .await?;
        let (raw_json, plan_type) = serialize_place_tpsl(
            self.transport.product_type(),
            &parsed,
            request,
            &effective_cid,
        )?;
        let attempt_id =
            match claim_bitget_intent(ledger, guard, &fingerprint, &effective_cid, &notional, now)
                .await?
            {
                BitgetClaimSlot::Acquired(id) => {
                    self.record_known_exit_key(
                        request.parent_intent_key.clone(),
                        request.exit_kind,
                        guard.intent_key.clone(),
                    );
                    id
                }
                BitgetClaimSlot::Existing(record) => {
                    return Ok(BitgetAlgoSubmitOutcome::AlreadyRecorded { record });
                }
            };
        verify_bitget_token_binding(&grant.permit, &grant.intent, guard.scope)?;
        let outcome = self
            .send_tpsl_post(
                guard.scope.mode,
                raw_json,
                &effective_cid,
                plan_type,
                clock,
                deadline,
            )
            .await;
        let ctx = BitgetDispatchRecordCtx {
            intent_key: guard.intent_key,
            attempt_id,
            client_order_id: effective_cid,
            requested_qty: &notional.requested_qty,
            claimed_at: now,
        };
        Ok(finish_algo_dispatch(ledger, ctx, outcome, clock).await)
    }

    async fn send_tpsl_post<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        raw_json: String,
        effective_cid: &str,
        plan_type: crate::adapters::bitget::types::BitgetPlanType,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BitgetAlgoDispatchOutcome, BitgetOrderError> {
        match self
            .transport
            .signed_post_raw(mode, BITGET_MIX_PLACE_TPSL_PATH, raw_json, clock, deadline)
            .await
            .map_err(map_connector_error)?
        {
            Ok(resp) => Ok(parse_place_tpsl_response(
                resp.status,
                &resp.headers,
                &resp.body,
                effective_cid,
                plan_type,
            )),
            Err(err) => Ok(BitgetAlgoDispatchOutcome::Unknown {
                reason: err.reason,
                rate_limit: err.rate_limit.map(|b| *b),
            }),
        }
    }

    /// Cancels one Linear Classic V2 TP/SL plan order (`cancel-plan-order`).
    pub async fn cancel_algo_order<L, C>(
        &self,
        guard: &BitgetWriteGuard<'_>,
        request: &BitgetCancelAlgoOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BitgetCancelAlgoSubmitOutcome, BitgetOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        validate_linear_classic_write(
            guard.scope,
            self.transport.is_uta(),
            "bitget_uta_attached_exits_unsupported",
        )?;
        let parsed = parse_bitget_symbol(Product::Linear, self.transport.demo, &request.symbol)
            .map_err(map_connector_error)?;
        validate_bitget_guard_identity(guard, &parsed.canonical, None)?;
        if !is_safe_identifier(&request.algo_id) {
            return Err(BitgetOrderError::pre_send_rejected(
                "invalid_bitget_algo_id",
            ));
        }
        let fingerprint = bitget_cancel_algo_fingerprint(guard.scope, request)?;
        let notional = zero_notional(guard.policy, None)?;
        let now = clock.now().map_err(|_| BitgetOrderError::ClockFailure)?;
        let grant = authorize_bitget_write(guard, &notional, &fingerprint, now)?;
        verify_original_algo_in_ledger(ledger, guard.scope, request, &parsed.canonical).await?;
        let raw_json = serialize_cancel_plan(self.transport.product_type(), &parsed, request)?;
        let cid = guard.intent_key.client_order_id();
        let attempt_id =
            match claim_bitget_intent(ledger, guard, &fingerprint, &cid, &notional, now).await? {
                BitgetClaimSlot::Acquired(id) => id,
                BitgetClaimSlot::Existing(record) => {
                    return Ok(BitgetCancelAlgoSubmitOutcome::AlreadyRecorded { record });
                }
            };
        verify_bitget_token_binding(&grant.permit, &grant.intent, guard.scope)?;
        let outcome = match self
            .transport
            .signed_post_raw(
                guard.scope.mode,
                BITGET_MIX_CANCEL_PLAN_PATH,
                raw_json,
                clock,
                deadline,
            )
            .await
            .map_err(map_connector_error)
        {
            Ok(Ok(resp)) => Ok(parse_cancel_plan_response(
                resp.status,
                &resp.headers,
                &resp.body,
                &request.algo_id,
            )),
            Ok(Err(err)) => Ok(BitgetCancelAlgoOutcome::Unknown {
                reason: err.reason,
                rate_limit: err.rate_limit.map(|b| *b),
            }),
            Err(err) => Err(err),
        };
        let ctx = BitgetDispatchRecordCtx {
            intent_key: guard.intent_key,
            attempt_id,
            client_order_id: cid,
            requested_qty: &notional.requested_qty,
            claimed_at: now,
        };
        Ok(finish_cancel_algo_dispatch(ledger, ctx, outcome, clock).await)
    }

    /// Sets Linear Classic V2 per-symbol margin mode (`isolated` or `crossed`).
    pub async fn set_margin_mode<C: Clock + ?Sized>(
        &self,
        guard: &BitgetWriteGuard<'_>,
        request: &BitgetSetMarginModeRequest,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BitgetAccountSettingOutcome, BitgetOrderError> {
        validate_linear_classic_write(
            guard.scope,
            self.transport.is_uta(),
            "bitget_uta_margin_mode_unsupported",
        )?;
        let parsed = parse_bitget_symbol(Product::Linear, self.transport.demo, &request.symbol)
            .map_err(map_connector_error)?;
        validate_bitget_guard_identity(guard, &parsed.canonical, None)?;
        let fingerprint = bitget_margin_mode_fingerprint(guard.scope, request)?;
        let notional = zero_notional(guard.policy, None)?;
        let now = clock.now().map_err(|_| BitgetOrderError::ClockFailure)?;
        let grant = authorize_bitget_write(guard, &notional, &fingerprint, now)?;
        verify_bitget_token_binding(&grant.permit, &grant.intent, guard.scope)?;
        let raw_json = serialize_set_margin_mode(self.transport.product_type(), &parsed, request)?;
        self.send_account_setting(
            guard.scope.mode,
            AccountSettingPost {
                path: BITGET_MIX_SET_MARGIN_MODE_PATH,
                raw_json,
                canonical: &parsed.canonical,
                expected_margin_mode: request.margin_mode,
            },
            clock,
            deadline,
        )
        .await
    }

    /// Sets Linear Classic V2 per-symbol leverage after verifying current `marginMode`.
    pub async fn set_leverage<C: Clock + ?Sized>(
        &self,
        guard: &BitgetWriteGuard<'_>,
        request: &BitgetSetLeverageRequest,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BitgetAccountSettingOutcome, BitgetOrderError> {
        validate_linear_classic_write(
            guard.scope,
            self.transport.is_uta(),
            "bitget_uta_leverage_unsupported",
        )?;
        let parsed = parse_bitget_symbol(Product::Linear, self.transport.demo, &request.symbol)
            .map_err(map_connector_error)?;
        validate_bitget_guard_identity(guard, &parsed.canonical, None)?;
        let fingerprint = bitget_leverage_fingerprint(guard.scope, request)?;
        let notional = zero_notional(guard.policy, None)?;
        let now = clock.now().map_err(|_| BitgetOrderError::ClockFailure)?;
        let grant = authorize_bitget_write(guard, &notional, &fingerprint, now)?;
        verify_bitget_token_binding(&grant.permit, &grant.intent, guard.scope)?;
        let current = fetch_bitget_leverage(
            &self.transport,
            guard.scope,
            &parsed.canonical,
            request.margin_mode,
            clock,
            deadline,
        )
        .await
        .map_err(map_connector_error)?;
        check_current_margin_mode(current, request.margin_mode)?;
        let raw_json = serialize_set_leverage(self.transport.product_type(), &parsed, request)?;
        self.send_account_setting(
            guard.scope.mode,
            AccountSettingPost {
                path: BITGET_MIX_SET_LEVERAGE_PATH,
                raw_json,
                canonical: &parsed.canonical,
                expected_margin_mode: request.margin_mode,
            },
            clock,
            deadline,
        )
        .await
    }

    async fn send_account_setting<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        post: AccountSettingPost<'_>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BitgetAccountSettingOutcome, BitgetOrderError> {
        match self
            .transport
            .signed_post_raw(mode, post.path, post.raw_json, clock, deadline)
            .await
            .map_err(map_connector_error)?
        {
            Ok(resp) => Ok(parse_account_setting_response(
                resp.status,
                &resp.headers,
                &resp.body,
                post.canonical,
                post.expected_margin_mode,
            )),
            Err(err) => Ok(BitgetAccountSettingOutcome::Unknown {
                reason: err.reason,
                rate_limit: err.rate_limit.map(|b| *b),
            }),
        }
    }
}

fn validate_linear_classic_write(
    scope: &Scope,
    is_uta: bool,
    uta_reason: &'static str,
) -> Result<(), BitgetOrderError> {
    validate_bitget_write_scope(scope)?;
    if scope.product != Product::Linear {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_operation_requires_linear",
        ));
    }
    if is_uta {
        return Err(BitgetOrderError::pre_send_rejected(uta_reason));
    }
    Ok(())
}

fn validate_exit_basics(
    guard: &BitgetWriteGuard<'_>,
    request: &BitgetAttachedExitRequest,
    canonical_symbol: &str,
) -> Result<(), BitgetOrderError> {
    validate_bitget_guard_identity(guard, canonical_symbol, None)?;
    request
        .parent_intent_key
        .validate()
        .map_err(map_gate_error)?;
    if &request.parent_intent_key == guard.intent_key {
        return Err(BitgetOrderError::pre_send_rejected(
            "bitget_exit_requires_distinct_intent_key",
        ));
    }
    if !is_safe_identifier(&request.parent_order_id) {
        return Err(BitgetOrderError::pre_send_rejected(
            "invalid_bitget_order_id",
        ));
    }
    if !bitget_is_valid_client_oid(&request.parent_client_oid) {
        return Err(BitgetOrderError::pre_send_rejected(
            "invalid_bitget_client_oid",
        ));
    }
    Ok(())
}

fn compute_exit_notional(
    parsed: &ParsedBitgetSymbol,
    request: &BitgetAttachedExitRequest,
) -> Result<BitgetNotionalSummary, BitgetOrderError> {
    let notional = request
        .qty
        .checked_mul(request.trigger_price)
        .ok_or_else(|| BitgetOrderError::pre_send_rejected("bitget_exit_notional_overflow"))?;
    let currency = Currency::new(&parsed.quote)
        .map_err(|_| BitgetOrderError::pre_send_rejected("invalid_bitget_quote_currency"))?;
    let requested_qty = Qty::parse(&bitget_format_plain_decimal(request.qty))
        .map_err(|_| BitgetOrderError::pre_send_rejected("non_positive_bitget_qty"))?;
    Ok(BitgetNotionalSummary {
        notional,
        currency,
        requested_qty,
        check_currency: true,
        unit: BitgetOrderUnit::BaseCoin,
    })
}
