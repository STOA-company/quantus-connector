//! Guarded DigitalX Open API v2 order/cancel client (`NoRetry`, default-off prod guard).
use std::{collections::BTreeSet, fmt, sync::Mutex};

use qb_types::{
    time::{Clock, Deadline},
    Currency, Observed, Qty,
};
use rust_decimal::Decimal;

use crate::{
    adapters::digitalx::{
        http::DigitalXTransport,
        order::{
            invalid_req, map_connector_err, DigitalXCancelOrderRequest,
            DigitalXCancelSubmitOutcome, DigitalXNewOrderRequest, DigitalXOrderError,
            DigitalXOrderSubmitOutcome, DigitalXWriteGuard,
        },
        order_dispatch::{
            claim_ledger, dispatch_delete, dispatch_post, verify_original_order, ClaimSlot,
            DeleteDispatchCtx, PostDispatchCtx,
        },
        order_gate::{
            authorize_digitalx_write, digitalx_cancel_fingerprint, digitalx_order_fingerprint,
            validate_new_order,
        },
        read::{fetch_digitalx_my_trades, fetch_digitalx_order},
        reconcile_eval::{evaluate_digitalx_reconcile, DigitalXReconcileReport},
        types::{digitalx_to_native_symbol, DigitalXConfig, DigitalXOrderLookup},
    },
    core::{is_safe_identifier, Mode},
    order::{ClaimRequest, OrderLedgerPort},
};

/// Single-dispatch guarded DigitalX order client (loopback/mock origins only; amend unsupported).
pub struct DigitalXOrderClient {
    transport: DigitalXTransport,
    sent_ids: Mutex<BTreeSet<String>>,
}

impl fmt::Debug for DigitalXOrderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DigitalXOrderClient")
            .field("origin", &self.transport.origin)
            .finish()
    }
}

impl DigitalXOrderClient {
    /// DigitalX Open API v2 does not support order amendments (`supports_amend = false`).
    pub const SUPPORTS_AMEND: bool = false;

    pub fn new(config: DigitalXConfig) -> Result<Self, DigitalXOrderError> {
        let transport = DigitalXTransport::new_for_write(config).map_err(map_connector_err)?;
        Ok(Self {
            transport,
            sent_ids: Mutex::new(BTreeSet::new()),
        })
    }

    pub async fn submit_order<L, C>(
        &self,
        guard: &DigitalXWriteGuard<'_>,
        request: &DigitalXNewOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<DigitalXOrderSubmitOutcome, DigitalXOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        let validated = validate_new_order(request, guard.intent_key)?;
        let fingerprint = digitalx_order_fingerprint(guard.intent_key, request)?;
        let now = clock.now().map_err(|_| DigitalXOrderError::ClockFailure)?;
        authorize_digitalx_write(
            guard,
            &request.symbol,
            Some(request.side),
            validated.notional,
            &fingerprint,
            now,
        )?;
        let req_qty = Qty::parse(&validated.amount_wire)
            .map_err(|_| invalid_req("digitalx_invalid_amount_qty"))?;
        let currency = Currency::new(&validated.quote_currency)
            .map_err(|_| invalid_req("digitalx_invalid_quote_currency"))?;
        let claim = ClaimRequest {
            intent_key: guard.intent_key.clone(),
            fingerprint: fingerprint.clone(),
            client_order_id: validated.client_order_id.clone(),
            requested_qty: req_qty.clone(),
            order_currency: currency,
            generation: guard.policy.generation,
            claimed_at: now,
        };
        let reservation = self.reserve_client_order_id(&validated.client_order_id)?;
        let attempt_id = match claim_ledger(ledger, &claim, &fingerprint).await? {
            ClaimSlot::Claimed(id) => {
                reservation.commit();
                id
            }
            ClaimSlot::Existing(record) => {
                return Ok(DigitalXOrderSubmitOutcome::AlreadyRecorded { record });
            }
        };
        let (dispatch, attempt_outcome) = dispatch_post(
            &self.transport,
            &PostDispatchCtx {
                mode: guard.policy.mode,
                request,
                validated: &validated,
                req_qty: &req_qty,
                claimed_at: now,
            },
            clock,
            deadline,
        )
        .await;
        let record = ledger
            .record_outcome(guard.intent_key, attempt_id, &attempt_outcome)
            .await
            .ok()
            .map(Box::new);
        Ok(DigitalXOrderSubmitOutcome::Dispatched {
            attempt_id,
            client_order_id: validated.client_order_id,
            outcome: Box::new(dispatch),
            record,
        })
    }

    pub async fn cancel_order<L, C>(
        &self,
        guard: &DigitalXWriteGuard<'_>,
        request: &DigitalXCancelOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<DigitalXCancelSubmitOutcome, DigitalXOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        let native = digitalx_to_native_symbol(&request.symbol)
            .map_err(|_| invalid_req("digitalx_invalid_symbol"))?;
        if !is_safe_identifier(&request.order_id) {
            return Err(invalid_req("digitalx_invalid_order_id"));
        }
        verify_original_order(ledger, guard.policy.account_id.as_str(), request).await?;
        let fingerprint = digitalx_cancel_fingerprint(guard.intent_key, request)?;
        let now = clock.now().map_err(|_| DigitalXOrderError::ClockFailure)?;
        authorize_digitalx_write(
            guard,
            &request.symbol,
            None,
            Decimal::ZERO,
            &fingerprint,
            now,
        )?;
        let zero_qty = Qty::parse("0").map_err(|_| invalid_req("digitalx_invalid_zero_qty"))?;
        let currency = Currency::new("NONE").map_err(|_| invalid_req("digitalx_invalid_ccy"))?;
        let claim = ClaimRequest {
            intent_key: guard.intent_key.clone(),
            fingerprint: fingerprint.clone(),
            client_order_id: guard.intent_key.client_order_id(),
            requested_qty: zero_qty.clone(),
            order_currency: currency,
            generation: guard.policy.generation,
            claimed_at: now,
        };
        let attempt_id = match claim_ledger(ledger, &claim, &fingerprint).await? {
            ClaimSlot::Claimed(id) => id,
            ClaimSlot::Existing(record) => {
                return Ok(DigitalXCancelSubmitOutcome::AlreadyRecorded { record });
            }
        };
        let (outcome, attempt_outcome) = dispatch_delete(
            &self.transport,
            &DeleteDispatchCtx {
                mode: guard.policy.mode,
                symbol: &request.symbol,
                native: &native,
                order_id: &request.order_id,
                zero_qty: &zero_qty,
                claimed_at: now,
            },
            clock,
            deadline,
        )
        .await;
        let record = ledger
            .record_outcome(guard.intent_key, attempt_id, &attempt_outcome)
            .await
            .ok()
            .map(Box::new);
        Ok(DigitalXCancelSubmitOutcome::Dispatched {
            attempt_id,
            outcome: Box::new(outcome),
            record,
        })
    }

    pub async fn reconcile_order<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        symbol: &str,
        lookup: &DigitalXOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<DigitalXReconcileReport>, DigitalXOrderError> {
        let order =
            match fetch_digitalx_order(&self.transport, mode, symbol, lookup, clock, deadline)
                .await
                .map_err(map_connector_err)?
            {
                Observed::Known(ord) => ord,
                Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
            };
        let trades = match fetch_digitalx_my_trades(
            &self.transport,
            mode,
            symbol,
            None,
            None,
            clock,
            deadline,
        )
        .await
        .map_err(map_connector_err)?
        {
            Observed::Known(rows) => rows,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
        Ok(evaluate_digitalx_reconcile(&order, &trades))
    }

    fn reserve_client_order_id(
        &self,
        cid: &str,
    ) -> Result<PendingClientOrderId<'_>, DigitalXOrderError> {
        let mut set = self
            .sent_ids
            .lock()
            .map_err(|_| DigitalXOrderError::LedgerUnavailable {
                reason: "digitalx_sent_ids_lock_poisoned".to_owned(),
            })?;
        if !set.insert(cid.to_owned()) {
            return Err(DigitalXOrderError::DuplicateClientOrderId {
                client_order_id: cid.to_owned(),
            });
        }
        Ok(PendingClientOrderId {
            sent_ids: &self.sent_ids,
            cid: cid.to_owned(),
            committed: false,
        })
    }
}

struct PendingClientOrderId<'a> {
    sent_ids: &'a Mutex<BTreeSet<String>>,
    cid: String,
    committed: bool,
}

impl PendingClientOrderId<'_> {
    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for PendingClientOrderId<'_> {
    fn drop(&mut self) {
        if !self.committed {
            if let Ok(mut set) = self.sent_ids.lock() {
                set.remove(&self.cid);
            }
        }
    }
}
