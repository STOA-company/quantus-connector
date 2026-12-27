//! Guarded Saxo OpenAPI write/amend/cancel client (`NoRetry`, default-off prod guard, ledger claim).
//!
//! Saxo has NO server-side duplicate guard (`ExternalReference` is not unique), so atomic
//! `OrderLedgerPort::claim_sending` before dispatch is the mandatory single-send barrier.
use std::fmt;

use qb_types::{
    time::{Clock, Deadline},
    Currency, Observed, Qty,
};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::{
    adapters::{
        digitalx::parse::parse_val_decimal,
        saxo::{
            cancel_dispatch::dispatch_cancel,
            env::reject_saxo_paper_network,
            http::SaxoTransport,
            order::{
                bad_req, map_saxo_conn_err, SaxoAmendOrderRequest, SaxoCancelOrderRequest,
                SaxoCancelSubmitOutcome, SaxoNewOrderRequest, SaxoOrderError,
                SaxoOrderSubmitOutcome, SaxoWriteGuard,
            },
            order_dispatch::{
                claim_slot, dispatch_amend, dispatch_place, verify_orig_in_ledger, AmendQtys,
                PlaceWire, Slot,
            },
            order_wire::{
                authorize_saxo_write, check_duration, check_instrument_allowed, encode_amend_body,
                encode_place_body, saxo_amend_fingerprint, saxo_cancel_fingerprint,
                saxo_order_fingerprint, validate_order_prices,
            },
            read::{find_saxo_order_row, resolve_saxo_order_status},
            types::{
                saxo_external_reference, SaxoConfig, SaxoInstrument, SaxoOrderSnapshot,
                SaxoTokenState,
            },
        },
    },
    core::is_safe_identifier,
    order::{ClaimRequest, OrderLedgerPort},
};

struct ClaimMeta<'a> {
    fingerprint: &'a crate::order::PayloadFingerprint,
    client_id: &'a str,
    qty: &'a Qty,
    currency_code: &'a str,
    claimed_at: qb_types::time::UtcInstant,
}

/// Single-dispatch guarded Saxo order/amend/cancel client (loopback/mock origins only).
pub struct SaxoOrderClient {
    transport: SaxoTransport,
}

impl fmt::Debug for SaxoOrderClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SaxoOrderClient")
            .field("mode", &self.transport.mode)
            .field("origin", &self.transport.origin)
            .field("base_path", &self.transport.base_path)
            .finish()
    }
}

impl SaxoOrderClient {
    pub fn new(config: SaxoConfig) -> Result<Self, SaxoOrderError> {
        let transport = SaxoTransport::new_for_write(config).map_err(map_saxo_conn_err)?;
        Ok(Self { transport })
    }

    pub fn token_state(&self) -> Option<SaxoTokenState> {
        self.transport.token_state()
    }

    pub async fn submit_order<L, C>(
        &self,
        guard: &SaxoWriteGuard<'_>,
        request: &SaxoNewOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<SaxoOrderSubmitOutcome, SaxoOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        reject_saxo_paper_network(self.transport.mode).map_err(map_saxo_conn_err)?;
        let inst = check_instrument_allowed(
            &self.transport.symbol_map,
            &self.transport.markets,
            &self.transport.asset_types,
            &request.symbol,
            request.market,
        )?;
        check_duration(request.duration, request.expire_at)?;
        let notional = validate_order_prices(
            request.order_type,
            request.quantity,
            request.price,
            request.stop_price,
            request.reference_price,
        )?;
        let fingerprint = saxo_order_fingerprint(guard.intent_key, request)?;
        let now = clock.now().map_err(|_| SaxoOrderError::ClockFailure)?;
        authorize_saxo_write(
            guard,
            &request.symbol,
            Some(request.side),
            notional,
            &fingerprint,
            now,
            self.transport.mode,
        )?;
        let raw_key = request
            .client_key
            .clone()
            .unwrap_or_else(|| guard.intent_key.client_order_id());
        let ext_ref = saxo_external_reference(&raw_key);
        let body = encode_place_body(self.transport.auth.account_key(), inst, request, &ext_ref)?;
        let qty =
            Qty::parse(&request.quantity.to_string()).map_err(|_| bad_req("saxo_invalid_qty"))?;
        let attempt_id = match self
            .claim_order_slot(
                ledger,
                guard,
                &ClaimMeta {
                    fingerprint: &fingerprint,
                    client_id: &ext_ref,
                    qty: &qty,
                    currency_code: request.market.default_currency(),
                    claimed_at: now,
                },
            )
            .await?
        {
            Slot::Claimed(id) => id,
            Slot::Existing(record) => {
                return Ok(SaxoOrderSubmitOutcome::AlreadyRecorded { record })
            }
        };
        let (outcome, attempt_outcome) = dispatch_place(
            &self.transport,
            PlaceWire {
                req: request,
                ext_ref: &ext_ref,
                body,
                qty: &qty,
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
        Ok(SaxoOrderSubmitOutcome::Dispatched {
            attempt_id,
            external_reference: ext_ref,
            outcome: Box::new(outcome),
            record,
        })
    }

    /// Reads working row for `FilledAmount` + existing `Duration`, then sends one `PATCH /trade/v2/orders`.
    pub async fn amend_order<L, C>(
        &self,
        guard: &SaxoWriteGuard<'_>,
        request: &SaxoAmendOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<SaxoOrderSubmitOutcome, SaxoOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        let now = clock.now().map_err(|_| SaxoOrderError::ClockFailure)?;
        let (inst, fingerprint) = self.validate_amend_guard(guard, request, now)?;
        let (filled, total, body) = self
            .prepare_amend_payload(inst, request, clock, deadline)
            .await?;
        let ext_ref = saxo_external_reference(&guard.intent_key.client_order_id());
        let qty =
            Qty::parse(&total.normalize().to_string()).map_err(|_| bad_req("saxo_invalid_qty"))?;
        let attempt_id = match self
            .claim_order_slot(
                ledger,
                guard,
                &ClaimMeta {
                    fingerprint: &fingerprint,
                    client_id: &ext_ref,
                    qty: &qty,
                    currency_code: request.market.default_currency(),
                    claimed_at: now,
                },
            )
            .await?
        {
            Slot::Claimed(id) => id,
            Slot::Existing(record) => {
                return Ok(SaxoOrderSubmitOutcome::AlreadyRecorded { record })
            }
        };
        let (outcome, attempt_outcome) = dispatch_amend(
            &self.transport,
            request,
            AmendQtys {
                filled,
                total,
                qty: &qty,
            },
            body,
            now,
            clock,
            deadline,
        )
        .await;
        let record = ledger
            .record_outcome(guard.intent_key, attempt_id, &attempt_outcome)
            .await
            .ok()
            .map(Box::new);
        Ok(SaxoOrderSubmitOutcome::Dispatched {
            attempt_id,
            external_reference: ext_ref,
            outcome: Box::new(outcome),
            record,
        })
    }

    fn validate_amend_guard(
        &self,
        guard: &SaxoWriteGuard<'_>,
        request: &SaxoAmendOrderRequest,
        now: qb_types::time::UtcInstant,
    ) -> Result<(&SaxoInstrument, crate::order::PayloadFingerprint), SaxoOrderError> {
        reject_saxo_paper_network(self.transport.mode).map_err(map_saxo_conn_err)?;
        if !is_safe_identifier(&request.order_id) {
            return Err(bad_req("saxo_invalid_order_id"));
        }
        let inst = check_instrument_allowed(
            &self.transport.symbol_map,
            &self.transport.markets,
            &self.transport.asset_types,
            &request.symbol,
            request.market,
        )?;
        if let Some(d) = request.duration {
            check_duration(d, request.expire_at)?;
        }
        let notional = validate_order_prices(
            request.order_type,
            request.new_remaining_qty,
            request.price,
            request.stop_price,
            request.reference_price,
        )?;
        let fp = saxo_amend_fingerprint(guard.intent_key, request)?;
        authorize_saxo_write(
            guard,
            &request.symbol,
            Some(request.side),
            notional,
            &fp,
            now,
            self.transport.mode,
        )?;
        Ok((inst, fp))
    }

    async fn claim_order_slot<L: OrderLedgerPort + ?Sized>(
        &self,
        ledger: &L,
        guard: &SaxoWriteGuard<'_>,
        meta: &ClaimMeta<'_>,
    ) -> Result<Slot, SaxoOrderError> {
        let ccy =
            Currency::new(meta.currency_code).map_err(|_| bad_req("saxo_invalid_currency"))?;
        let req = ClaimRequest {
            intent_key: guard.intent_key.clone(),
            fingerprint: meta.fingerprint.clone(),
            client_order_id: meta.client_id.to_owned(),
            requested_qty: meta.qty.clone(),
            order_currency: ccy,
            generation: guard.policy.generation,
            claimed_at: meta.claimed_at,
        };
        claim_slot(ledger, &req, meta.fingerprint).await
    }

    async fn prepare_amend_payload<C: Clock + ?Sized>(
        &self,
        inst: &SaxoInstrument,
        request: &SaxoAmendOrderRequest,
        clock: &C,
        deadline: Deadline,
    ) -> Result<(Decimal, Decimal, Vec<u8>), SaxoOrderError> {
        let row =
            match find_saxo_order_row(&self.transport, &request.order_id, false, clock, deadline)
                .await
                .map_err(map_saxo_conn_err)?
            {
                Ok(Some(r)) => r,
                Ok(None) => return Err(bad_req("saxo_amend_order_not_working")),
                Err(reason) => return Err(SaxoOrderError::InvalidRequest { reason }),
            };
        if row.get("Status").and_then(Value::as_str) == Some("Filled") {
            return Err(bad_req("TooLateToChangeOrder"));
        }
        let filled = match row.get("FilledAmount") {
            None | Some(Value::Null) => Decimal::ZERO,
            Some(v) => parse_val_decimal(Some(v)).ok_or_else(|| bad_req("saxo_bad_filled"))?,
        };
        let total = filled
            .checked_add(Decimal::from(request.new_remaining_qty))
            .ok_or_else(|| bad_req("saxo_amend_qty_overflow"))?;
        let asset_s = row
            .get("AssetType")
            .and_then(Value::as_str)
            .unwrap_or(inst.asset_type.as_wire_str());
        let body = encode_amend_body(
            self.transport.auth.account_key(),
            &request.order_id,
            total,
            asset_s,
            request,
            row.get("Duration"),
        )?;
        Ok((filled, total, body))
    }

    /// Sends one `DELETE /trade/v2/orders/{orderId}?AccountKey=...`.
    /// Ack is NOT proof: checks `Status=All`, then `/cs/v1/audit/orderactivities EntryType=Last`.
    pub async fn cancel_order<L, C>(
        &self,
        guard: &SaxoWriteGuard<'_>,
        request: &SaxoCancelOrderRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<SaxoCancelSubmitOutcome, SaxoOrderError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        reject_saxo_paper_network(self.transport.mode).map_err(map_saxo_conn_err)?;
        if !is_safe_identifier(&request.order_id) {
            return Err(bad_req("saxo_invalid_order_id"));
        }
        verify_orig_in_ledger(ledger, &guard.policy.account_id, request).await?;
        let fingerprint = saxo_cancel_fingerprint(guard.intent_key, request)?;
        let now = clock.now().map_err(|_| SaxoOrderError::ClockFailure)?;
        authorize_saxo_write(
            guard,
            &request.symbol,
            None,
            Decimal::ZERO,
            &fingerprint,
            now,
            self.transport.mode,
        )?;
        let zero = Qty::parse("0").map_err(|_| bad_req("saxo_zero_qty_err"))?;
        let cid = guard.intent_key.client_order_id();
        let meta = ClaimMeta {
            fingerprint: &fingerprint,
            client_id: &cid,
            qty: &zero,
            currency_code: request.market.default_currency(),
            claimed_at: now,
        };
        let attempt_id = match self.claim_order_slot(ledger, guard, &meta).await? {
            Slot::Claimed(id) => id,
            Slot::Existing(record) => {
                return Ok(SaxoCancelSubmitOutcome::AlreadyRecorded { record })
            }
        };
        let (outcome, attempt_outcome) =
            dispatch_cancel(&self.transport, request, &zero, now, clock, deadline).await;
        let record = ledger
            .record_outcome(guard.intent_key, attempt_id, &attempt_outcome)
            .await
            .ok()
            .map(Box::new);
        Ok(SaxoCancelSubmitOutcome::Dispatched {
            attempt_id,
            outcome: Box::new(outcome),
            record,
        })
    }

    pub async fn reconcile_order<C: Clock + ?Sized>(
        &self,
        order_id: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<SaxoOrderSnapshot>, SaxoOrderError> {
        resolve_saxo_order_status(&self.transport, order_id, clock, deadline)
            .await
            .map_err(map_saxo_conn_err)
    }
}
