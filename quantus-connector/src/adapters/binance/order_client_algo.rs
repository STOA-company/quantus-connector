//! Linear-only attached protective exit (`algoOrder`) public write methods on [`BinanceOrderClient`].
use qb_types::time::{Clock, Deadline};

use crate::{
    adapters::binance::{
        order::{BinanceAttachedExitRequest, BinanceCancelAlgoOrderRequest},
        order_client::BinanceOrderClient,
        order_fingerprint::{
            binance_attached_exit_fingerprint, binance_cancel_algo_fingerprint, map_connector_error,
        },
        order_gate::{authorize_binance_write, validate_binance_guard_identity, BinanceWriteGuard},
        order_ledger::{
            claim_binance_intent, verify_original_algo_order_in_ledger,
            verify_parent_order_for_exit, BinanceClaimSlot, BinanceDispatchRecordCtx,
        },
        order_ledger_algo::{finish_algo_dispatch, finish_cancel_algo_dispatch},
        order_outcomes::{
            BinanceAlgoSubmitOutcome, BinanceCancelAlgoSubmitOutcome, BinanceOrderError,
        },
        order_validate::zero_binance_cancel_notional,
        order_validate_exit::{
            resolve_client_algo_id, validate_and_compute_exit_notional,
            validate_cancel_algo_request_basics,
        },
        order_wire::{serialize_and_verify_attached_exit, serialize_and_verify_cancel_algo},
        types::parse_binance_symbol,
    },
    order::OrderLedgerPort,
};

impl BinanceOrderClient {
    /// Submits a Linear-only protective exit leg (`POST /fapi/v1/algoOrder`, `reduceOnly=true`).
    pub async fn submit_attached_exit<L, C>(
        &self,
        guard: &BinanceWriteGuard<'_>,
        request: &BinanceAttachedExitRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BinanceAlgoSubmitOutcome, BinanceOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        self.guard_client_pre_send(guard.scope)?;
        let parsed = parse_binance_symbol(guard.scope.product, &request.symbol)
            .map_err(map_connector_error)?;
        validate_binance_guard_identity(guard, &parsed.canonical, Some(request.side))?;
        let notional =
            validate_and_compute_exit_notional(guard.scope, guard.intent_key, &parsed, request)?;
        let effective_algo_cid = resolve_client_algo_id(guard.intent_key, request)?;
        let fingerprint = binance_attached_exit_fingerprint(guard.scope, request)?;
        let now = clock.now().map_err(|_| BinanceOrderError::ClockFailure)?;
        let grant = authorize_binance_write(guard, &notional, &fingerprint, now)?;
        verify_parent_order_for_exit(ledger, guard.scope, request, &parsed.canonical).await?;
        let prepared = serialize_and_verify_attached_exit(&parsed, request, &effective_algo_cid)?;
        let attempt_id = match claim_binance_intent(
            ledger,
            guard,
            &fingerprint,
            &effective_algo_cid,
            &notional,
            now,
        )
        .await?
        {
            BinanceClaimSlot::Acquired(id) => id,
            BinanceClaimSlot::Existing(record) => {
                return Ok(BinanceAlgoSubmitOutcome::AlreadyRecorded { record });
            }
        };
        let dispatch = self
            .dispatch_attached_exit_wire(
                grant,
                guard.scope,
                prepared,
                &request.parent_client_order_id,
                clock,
                deadline,
            )
            .await;
        let ctx = BinanceDispatchRecordCtx {
            intent_key: guard.intent_key,
            attempt_id,
            client_order_id: effective_algo_cid,
            requested_qty: &notional.requested_qty,
            claimed_at: now,
        };
        Ok(finish_algo_dispatch(ledger, ctx, dispatch, clock).await)
    }

    /// Cancels a single Linear protective exit leg (`DELETE /fapi/v1/algoOrder`).
    pub async fn cancel_algo_order<L, C>(
        &self,
        guard: &BinanceWriteGuard<'_>,
        request: &BinanceCancelAlgoOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BinanceCancelAlgoSubmitOutcome, BinanceOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        self.guard_client_pre_send(guard.scope)?;
        let parsed = parse_binance_symbol(guard.scope.product, &request.symbol)
            .map_err(map_connector_error)?;
        validate_binance_guard_identity(guard, &parsed.canonical, None)?;
        validate_cancel_algo_request_basics(
            guard.scope,
            guard.intent_key,
            request,
            &parsed.canonical,
        )?;
        let fingerprint = binance_cancel_algo_fingerprint(guard.scope, request)?;
        let notional = zero_binance_cancel_notional(guard.policy)?;
        let now = clock.now().map_err(|_| BinanceOrderError::ClockFailure)?;
        let grant = authorize_binance_write(guard, &notional, &fingerprint, now)?;
        verify_original_algo_order_in_ledger(ledger, guard.scope, request, &parsed.canonical)
            .await?;
        let prepared = serialize_and_verify_cancel_algo(request)?;
        let cancel_cid = guard.intent_key.client_order_id();
        let attempt_id =
            match claim_binance_intent(ledger, guard, &fingerprint, &cancel_cid, &notional, now)
                .await?
            {
                BinanceClaimSlot::Acquired(id) => id,
                BinanceClaimSlot::Existing(record) => {
                    return Ok(BinanceCancelAlgoSubmitOutcome::AlreadyRecorded { record });
                }
            };
        let dispatch = self
            .dispatch_cancel_algo_wire(grant, guard.scope, prepared, clock, deadline)
            .await;
        let ctx = BinanceDispatchRecordCtx {
            intent_key: guard.intent_key,
            attempt_id,
            client_order_id: cancel_cid,
            requested_qty: &notional.requested_qty,
            claimed_at: now,
        };
        Ok(finish_cancel_algo_dispatch(ledger, ctx, dispatch, clock).await)
    }
}
