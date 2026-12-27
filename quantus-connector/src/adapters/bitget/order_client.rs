//! Guarded Bitget V2/V3 write client enforcing double-evidence policy/approval + ledger claims.
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Mutex,
};

use qb_types::time::{Clock, Deadline};

use crate::{
    adapters::bitget::{
        errors::{BitgetErrorKind, BitgetWireError},
        http::BitgetTransport,
        order::{
            BitgetCancelOrderRequest, BitgetCancelOutcome, BitgetCancelSubmitOutcome,
            BitgetNewOrderRequest, BitgetOrderDispatchOutcome, BitgetOrderError,
            BitgetOrderSubmitOutcome,
        },
        order_fingerprint::{
            bitget_cancel_fingerprint, bitget_order_fingerprint, map_connector_error,
            resolve_client_oid, validate_and_compute_order_notional, zero_notional,
        },
        order_gate::{
            authorize_bitget_write, validate_bitget_guard_identity, validate_bitget_write_scope,
            validate_cancel_basics, verify_bitget_token_binding, BitgetDispatchGrant,
            BitgetWriteGuard,
        },
        order_ledger::{
            claim_bitget_cancel_intent, claim_bitget_intent, finish_cancel_dispatch,
            finish_order_dispatch, verify_original_order_in_ledger, BitgetClaimSlot,
            BitgetDispatchRecordCtx,
        },
        order_wire::{
            map_cancel_wire_error, map_order_wire_error, parse_cancel_order_response,
            parse_place_order_response, serialize_cancel_order_v2, serialize_cancel_order_v3,
            serialize_new_order_v2, serialize_new_order_v3, uta_incompatibility_rejection,
            verify_cancel_order_wire, verify_new_order_wire, PreparedCancelWire,
            PreparedNewOrderWire,
        },
        types::{parse_bitget_symbol, BitgetExitKind, BitgetOrderUnit, ParsedBitgetSymbol},
        BitgetConfig,
    },
    cancel_ledger::CancelLedgerPort,
    core::Scope,
    order::{IntentKey, OrderLedgerPort},
};

/// Guarded Bitget V2/V3 write client separated from `Broker<ReadOnly>`.
///
/// Unconditionally requires loopback/mock origin hosts (ignores `allow_approved_external_read_hosts`)
/// and rejects `Mode::Live` fail-closed.
///
/// [`BitgetOrderClient::submit_order`] requires [`BitgetWriteGuard`] and [`OrderLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{BitgetNewOrderRequest, BitgetOrderClient, Scope};
/// async fn unguarded_bitget_submit(
///     client: &BitgetOrderClient,
///     scope: &Scope,
///     req: &BitgetNewOrderRequest,
///     clock: &FixedClock,
///     deadline: Deadline,
/// ) {
///     let _ = client.submit_order(scope, req, clock, deadline).await;
/// }
/// ```
///
/// [`BitgetOrderClient::cancel_order`] requires [`BitgetWriteGuard`] and [`CancelLedgerPort`]:
///
/// ```compile_fail,E0061
/// use qb_types::time::{Deadline, FixedClock};
/// use quantus_connector::{BitgetCancelOrderRequest, BitgetOrderClient, Scope};
/// async fn unguarded_bitget_cancel(
///     client: &BitgetOrderClient,
///     scope: &Scope,
///     req: &BitgetCancelOrderRequest,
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
/// use qb_types::time::FixedClock;
/// use quantus_connector::BitgetOrderClient;
/// fn bypass_private_bitget_dispatch() {
///     let _ = BitgetOrderClient::dispatch_new_order_wire::<FixedClock>;
/// }
/// ```
pub struct BitgetOrderClient {
    pub(crate) transport: BitgetTransport,
    pub(crate) known_exit_keys: Mutex<BTreeMap<(IntentKey, BitgetExitKind), BTreeSet<IntentKey>>>,
}

impl fmt::Debug for BitgetOrderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BitgetOrderClient")
            .field("origin", &self.transport.origin)
            .field("demo", &self.transport.demo)
            .field("uta_active", &self.transport.is_uta())
            .field("max_pages", &self.transport.max_pages)
            .finish()
    }
}

impl BitgetOrderClient {
    /// Builds a guarded Bitget write client strictly restricted to loopback/mock origins.
    pub fn new(config: BitgetConfig) -> Result<Self, BitgetOrderError> {
        let transport = BitgetTransport::new(config).map_err(map_connector_error)?;
        Ok(Self {
            transport,
            known_exit_keys: Mutex::new(BTreeMap::new()),
        })
    }

    pub fn is_uta_active(&self) -> bool {
        self.transport.is_uta()
    }

    pub fn http_attempts(&self) -> usize {
        self.transport.http_attempts()
    }

    pub fn live_write_calls(&self) -> usize {
        self.transport.live_write_calls()
    }

    pub(crate) fn known_exit_keys_for(
        &self,
        parent: &IntentKey,
        kind: BitgetExitKind,
    ) -> Result<Vec<IntentKey>, BitgetOrderError> {
        let map = self
            .known_exit_keys
            .lock()
            .map_err(|_| BitgetOrderError::LedgerUnavailable {
                reason: "bitget_known_exit_keys_lock_poisoned".to_owned(),
            })?;
        Ok(map
            .get(&(parent.clone(), kind))
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default())
    }

    pub(crate) fn record_known_exit_key(
        &self,
        parent: IntentKey,
        kind: BitgetExitKind,
        exit_key: IntentKey,
    ) {
        if let Ok(mut map) = self.known_exit_keys.lock() {
            map.entry((parent, kind)).or_default().insert(exit_key);
        }
    }

    /// Submits a Bitget Spot or Linear order through policy/approval + atomic ledger claim.
    ///
    /// On a definitive `40085` ("Unified Account mode") rejection in non-demo `ClassicAuto` mode,
    /// switches this client to UTA V3 and replays ONCE against `/api/v3/trade/place-order` —
    /// unless `isolated` margin or attached `tp_px`/`sl_px` is requested (refused fail-closed).
    pub async fn submit_order<L, C>(
        &self,
        guard: &BitgetWriteGuard<'_>,
        request: &BitgetNewOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BitgetOrderSubmitOutcome, BitgetOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        validate_bitget_write_scope(guard.scope)?;
        let parsed = parse_bitget_symbol(guard.scope.product, self.transport.demo, &request.symbol)
            .map_err(map_connector_error)?;
        validate_bitget_guard_identity(guard, &parsed.canonical, Some(request.side))?;
        let effective_cid = resolve_client_oid(guard.intent_key, request.client_oid.as_deref())?;
        let notional = validate_and_compute_order_notional(
            guard.scope,
            &parsed,
            request,
            self.transport.is_uta(),
        )?;
        let fingerprint = bitget_order_fingerprint(guard.scope, request)?;
        let now = clock.now().map_err(|_| BitgetOrderError::ClockFailure)?;
        let grant = authorize_bitget_write(guard, &notional, &fingerprint, now)?;
        let initial = self.prepare_order_wire(guard.scope, &parsed, request, &effective_cid)?;
        let attempt_id =
            match claim_bitget_intent(ledger, guard, &fingerprint, &effective_cid, &notional, now)
                .await?
            {
                BitgetClaimSlot::Acquired(id) => id,
                BitgetClaimSlot::Existing(record) => {
                    let (requested_base_qty, requested_quote_amount) = match notional.unit {
                        BitgetOrderUnit::BaseCoin => (Some(request.qty), None),
                        BitgetOrderUnit::QuoteCoin => (None, Some(request.qty)),
                    };
                    return Ok(BitgetOrderSubmitOutcome::AlreadyRecorded {
                        record,
                        unit: notional.unit,
                        requested_base_qty,
                        requested_quote_amount,
                    });
                }
            };
        let dispatch = self
            .dispatch_order_with_uta(
                grant,
                guard.scope,
                (&parsed, request, initial),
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
        Ok(finish_order_dispatch(ledger, ctx, &notional.currency, dispatch, clock).await)
    }

    /// Cancels a ledger-verified Bitget order on [`CancelLedgerPort`].
    pub async fn cancel_order<L, C>(
        &self,
        guard: &BitgetWriteGuard<'_>,
        request: &BitgetCancelOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BitgetCancelSubmitOutcome, BitgetOrderError>
    where
        L: CancelLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        validate_bitget_write_scope(guard.scope)?;
        let parsed = parse_bitget_symbol(guard.scope.product, self.transport.demo, &request.symbol)
            .map_err(map_connector_error)?;
        validate_bitget_guard_identity(guard, &parsed.canonical, None)?;
        validate_cancel_basics(guard, request, &parsed.canonical)?;
        let fingerprint = bitget_cancel_fingerprint(guard.scope, request)?;
        let notional = zero_notional(guard.policy, None)?;
        let now = clock.now().map_err(|_| BitgetOrderError::ClockFailure)?;
        let grant = authorize_bitget_write(guard, &notional, &fingerprint, now)?;
        let parent =
            verify_original_order_in_ledger(ledger, guard.scope, request, &parsed.canonical)
                .await?;
        let initial = self.prepare_cancel_wire(guard.scope, &parsed, request)?;
        let cancel_cid = guard.intent_key.client_order_id();
        let attempt_id = match claim_bitget_cancel_intent(
            ledger,
            guard,
            &request.original_intent_key,
            &fingerprint,
            &cancel_cid,
            &parent,
            now,
        )
        .await?
        {
            BitgetClaimSlot::Acquired(id) => id,
            BitgetClaimSlot::Existing(record) => {
                return Ok(BitgetCancelSubmitOutcome::AlreadyRecorded { record });
            }
        };
        let dispatch = self
            .dispatch_cancel_with_uta(grant, guard.scope, request, initial, clock, deadline)
            .await;
        let ctx = BitgetDispatchRecordCtx {
            intent_key: guard.intent_key,
            attempt_id,
            client_order_id: cancel_cid,
            requested_qty: &parent.requested_qty,
            claimed_at: now,
        };
        Ok(finish_cancel_dispatch(ledger, ctx, dispatch, clock).await)
    }

    fn prepare_order_wire(
        &self,
        scope: &Scope,
        parsed: &ParsedBitgetSymbol,
        request: &BitgetNewOrderRequest,
        effective_cid: &str,
    ) -> Result<PreparedNewOrderWire, BitgetOrderError> {
        if self.transport.is_uta() {
            serialize_new_order_v3(scope, parsed, request, effective_cid)
        } else {
            serialize_new_order_v2(
                scope,
                self.transport.product_type(),
                parsed,
                request,
                effective_cid,
            )
        }
    }

    fn prepare_cancel_wire(
        &self,
        scope: &Scope,
        parsed: &ParsedBitgetSymbol,
        request: &BitgetCancelOrderRequest,
    ) -> Result<PreparedCancelWire, BitgetOrderError> {
        if self.transport.is_uta() {
            serialize_cancel_order_v3(scope, request)
        } else {
            serialize_cancel_order_v2(scope, self.transport.product_type(), parsed, request)
        }
    }

    pub(crate) async fn dispatch_new_order_wire<C: Clock + ?Sized>(
        &self,
        grant: &BitgetDispatchGrant,
        scope: &Scope,
        prepared: &PreparedNewOrderWire,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<BitgetOrderDispatchOutcome, BitgetWireError>, BitgetOrderError> {
        validate_bitget_write_scope(scope)?;
        verify_bitget_token_binding(&grant.permit, &grant.intent, scope)?;
        verify_new_order_wire(prepared)?;
        match self
            .transport
            .signed_post_raw(
                scope.mode,
                prepared.path,
                prepared.raw_json.clone(),
                clock,
                deadline,
            )
            .await
            .map_err(map_connector_error)?
        {
            Ok(resp) => Ok(parse_place_order_response(
                resp.status,
                &resp.headers,
                &resp.body,
                prepared,
            )),
            Err(err) => Ok(Err(err)),
        }
    }

    async fn dispatch_order_with_uta<C: Clock + ?Sized>(
        &self,
        grant: BitgetDispatchGrant,
        scope: &Scope,
        input: (
            &ParsedBitgetSymbol,
            &BitgetNewOrderRequest,
            PreparedNewOrderWire,
        ),
        clock: &C,
        deadline: Deadline,
    ) -> Result<BitgetOrderDispatchOutcome, BitgetOrderError> {
        let (parsed, request, initial) = input;
        match self
            .dispatch_new_order_wire(&grant, scope, &initial, clock, deadline)
            .await?
        {
            Ok(out) => Ok(out),
            Err(err)
                if !initial.used_uta_v3
                    && err.kind == BitgetErrorKind::UnifiedAccountMode
                    && self.transport.try_mark_uta() =>
            {
                if let Some(rej) = uta_incompatibility_rejection(request) {
                    return Ok(rej);
                }
                let v3 =
                    serialize_new_order_v3(scope, parsed, request, &initial.expected_client_oid)?;
                match self
                    .dispatch_new_order_wire(&grant, scope, &v3, clock, deadline)
                    .await?
                {
                    Ok(out) => Ok(out),
                    Err(v3_err) => Ok(map_order_wire_error(v3_err)),
                }
            }
            Err(err) => Ok(map_order_wire_error(err)),
        }
    }

    async fn dispatch_cancel_with_uta<C: Clock + ?Sized>(
        &self,
        grant: BitgetDispatchGrant,
        scope: &Scope,
        request: &BitgetCancelOrderRequest,
        initial: PreparedCancelWire,
        clock: &C,
        deadline: Deadline,
    ) -> Result<BitgetCancelOutcome, BitgetOrderError> {
        match self
            .send_cancel_once(&grant, scope, &initial, clock, deadline)
            .await?
        {
            Ok(out) => Ok(out),
            Err(err)
                if !initial.used_uta_v3
                    && err.kind == BitgetErrorKind::UnifiedAccountMode
                    && self.transport.try_mark_uta() =>
            {
                let v3 = serialize_cancel_order_v3(scope, request)?;
                match self
                    .send_cancel_once(&grant, scope, &v3, clock, deadline)
                    .await?
                {
                    Ok(out) => Ok(out),
                    Err(v3_err) => Ok(map_cancel_wire_error(v3_err)),
                }
            }
            Err(err) => Ok(map_cancel_wire_error(err)),
        }
    }

    async fn send_cancel_once<C: Clock + ?Sized>(
        &self,
        grant: &BitgetDispatchGrant,
        scope: &Scope,
        prepared: &PreparedCancelWire,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Result<BitgetCancelOutcome, BitgetWireError>, BitgetOrderError> {
        validate_bitget_write_scope(scope)?;
        verify_bitget_token_binding(&grant.permit, &grant.intent, scope)?;
        verify_cancel_order_wire(prepared)?;
        match self
            .transport
            .signed_post_raw(
                scope.mode,
                prepared.path,
                prepared.raw_json.clone(),
                clock,
                deadline,
            )
            .await
            .map_err(map_connector_error)?
        {
            Ok(resp) => Ok(parse_cancel_order_response(
                resp.status,
                &resp.headers,
                &resp.body,
                prepared,
            )),
            Err(err) => Ok(Err(err)),
        }
    }
}
