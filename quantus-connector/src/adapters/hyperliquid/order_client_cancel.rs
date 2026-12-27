//! Parent-linked Hyperliquid cancel-by-OID and cancel-by-CLOID operations over `CancelLedgerPort`.
use qb_types::{
    time::{Clock, Deadline},
    Qty,
};
use rust_decimal::Decimal;

use crate::{
    adapters::hyperliquid::{
        env::{hl_normalize_cloid, hl_normalize_coin},
        errors::{HlError, HlErrorKind},
        order::{HlCancelByCloidRequest, HlCancelRequest, HlCancelSubmitOutcome},
        order_client::HlOrderClient,
        order_dispatch::ClaimSlot,
        order_dispatch_cancel::{claim_hl_cancel_intent, send_and_record_cancel, CancelSendCtx},
        order_gate::{
            hl_cancel_by_cloid_fingerprint, hl_cancel_fingerprint, hl_derive_cancel_cloid,
            hl_gate_cancel, HlWriteGuard,
        },
        order_wire::HlTypedL1Action,
        precision::hl_validate_size,
        signing::HlSignerPort,
    },
    cancel_ledger::CancelLedgerPort,
    core::parse_strict_decimal,
    order::{IntentKey, LedgerState},
    reconcile::ReconcileStatus,
};

impl<S: HlSignerPort> HlOrderClient<S> {
    /// Cancels a single parent order by numeric Hyperliquid `oid` through `CancelLedgerPort`
    /// (`order_cancel_links`), full-remainder verification, and sealed `POST /exchange`.
    pub async fn cancel_order<L, C>(
        &self,
        guard: &HlWriteGuard<'_>,
        request: &HlCancelRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<HlCancelSubmitOutcome, HlError>
    where
        L: CancelLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        if deadline.remaining().is_none_or(|rem| rem.is_zero()) {
            return Err(HlError::new(
                HlErrorKind::HttpError,
                "hl_deadline_expired_before_claim",
            ));
        }
        let now = clock
            .now()
            .map_err(|_| HlError::new(HlErrorKind::ClockFailure, "hl_clock_failure"))?;
        let fp = hl_cancel_fingerprint(
            self.env(),
            guard.scope,
            &self.account,
            guard.intent_key,
            request,
        )?;
        let gate_ctx = self.gate_ctx();
        let (asset_index, sz_decimals, earliest_exp) = hl_gate_cancel(
            &gate_ctx,
            guard,
            &request.coin,
            request.asset_index,
            &fp,
            now,
        )?;
        verify_cancel_parent(
            ledger,
            guard.intent_key,
            &request.parent_intent_key,
            &request.coin,
            &request.full_remaining_qty,
            sz_decimals,
            CancelTargetMatch::Oid(request.oid),
        )
        .await?;
        let action = HlTypedL1Action::Cancel {
            cancels: vec![(asset_index, request.oid)],
        };
        let cancel_cloid = hl_derive_cancel_cloid(guard.intent_key)?;
        let prepared = self
            .prepare_signed_l1(
                &action,
                cancel_cloid.clone(),
                now,
                earliest_exp,
                guard.scope.mode,
                ledger,
            )
            .await?;
        let attempt_id = match claim_hl_cancel_intent(
            guard,
            &request.parent_intent_key,
            &fp,
            &cancel_cloid,
            &request.full_remaining_qty,
            now,
            ledger,
        )
        .await?
        {
            ClaimSlot::Claimed(id) => id,
            ClaimSlot::AlreadyClaimed(record) => {
                return Ok(HlCancelSubmitOutcome::AlreadyRecorded { record });
            }
        };
        let send_ctx = CancelSendCtx {
            guard,
            prepared,
            attempt_id,
            vendor_tag: format!("hl-cancel-oid-{}", request.oid),
            cancel_qty: request.full_remaining_qty.clone(),
            claimed_at: now,
        };
        send_and_record_cancel(&self.http, send_ctx, ledger, clock, deadline).await
    }

    /// Cancels a single parent order by 128-bit `cloid` through `CancelLedgerPort`
    /// (`order_cancel_links`), full-remainder verification, and sealed `POST /exchange`.
    pub async fn cancel_by_cloid<L, C>(
        &self,
        guard: &HlWriteGuard<'_>,
        request: &HlCancelByCloidRequest,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<HlCancelSubmitOutcome, HlError>
    where
        L: CancelLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        if deadline.remaining().is_none_or(|rem| rem.is_zero()) {
            return Err(HlError::new(
                HlErrorKind::HttpError,
                "hl_deadline_expired_before_claim",
            ));
        }
        let now = clock
            .now()
            .map_err(|_| HlError::new(HlErrorKind::ClockFailure, "hl_clock_failure"))?;
        let fp = hl_cancel_by_cloid_fingerprint(
            self.env(),
            guard.scope,
            &self.account,
            guard.intent_key,
            request,
        )?;
        let gate_ctx = self.gate_ctx();
        let (asset_index, sz_decimals, earliest_exp) = hl_gate_cancel(
            &gate_ctx,
            guard,
            &request.coin,
            request.asset_index,
            &fp,
            now,
        )?;
        let target_cloid = hl_normalize_cloid(&request.cloid)?;
        verify_cancel_parent(
            ledger,
            guard.intent_key,
            &request.parent_intent_key,
            &request.coin,
            &request.full_remaining_qty,
            sz_decimals,
            CancelTargetMatch::Cloid(&target_cloid),
        )
        .await?;
        let action = HlTypedL1Action::CancelByCloid {
            cancels: vec![(asset_index, target_cloid.clone())],
        };
        let cancel_cloid = hl_derive_cancel_cloid(guard.intent_key)?;
        let prepared = self
            .prepare_signed_l1(
                &action,
                cancel_cloid.clone(),
                now,
                earliest_exp,
                guard.scope.mode,
                ledger,
            )
            .await?;
        let attempt_id = match claim_hl_cancel_intent(
            guard,
            &request.parent_intent_key,
            &fp,
            &cancel_cloid,
            &request.full_remaining_qty,
            now,
            ledger,
        )
        .await?
        {
            ClaimSlot::Claimed(id) => id,
            ClaimSlot::AlreadyClaimed(record) => {
                return Ok(HlCancelSubmitOutcome::AlreadyRecorded { record });
            }
        };
        let send_ctx = CancelSendCtx {
            guard,
            prepared,
            attempt_id,
            vendor_tag: format!("hl-cancel-cloid-{target_cloid}"),
            cancel_qty: request.full_remaining_qty.clone(),
            claimed_at: now,
        };
        send_and_record_cancel(&self.http, send_ctx, ledger, clock, deadline).await
    }
}

enum CancelTargetMatch<'a> {
    Oid(u64),
    Cloid(&'a str),
}

async fn verify_cancel_parent<L: CancelLedgerPort + ?Sized>(
    ledger: &L,
    cancel_key: &IntentKey,
    parent_key: &IntentKey,
    raw_coin: &str,
    cancel_qty: &Qty,
    sz_decimals: u32,
    target: CancelTargetMatch<'_>,
) -> Result<(), HlError> {
    if cancel_key == parent_key {
        return Err(HlError::invalid_order("hl_cancel_self_link"));
    }
    if cancel_key.account_id != parent_key.account_id || cancel_key.side != parent_key.side {
        return Err(HlError::invalid_order("hl_cancel_parent_scope_mismatch"));
    }
    let norm_coin = hl_normalize_coin(raw_coin)?;
    if hl_normalize_coin(&parent_key.instrument_id)? != norm_coin {
        return Err(HlError::invalid_order("hl_cancel_parent_coin_mismatch"));
    }
    let cancel_dec = parse_strict_decimal(&cancel_qty.value())
        .ok_or_else(|| HlError::precision("hl_cancel_invalid_qty"))?;
    let cancel_dec = hl_validate_size(cancel_dec, sz_decimals)?;
    let parent = ledger
        .load_record(parent_key)
        .await
        .map_err(|e| HlError::new(HlErrorKind::LedgerError, e.reason))?
        .ok_or_else(|| HlError::invalid_order("hl_cancel_parent_not_found"))?;
    if parent.order_currency.as_str() != "USDC" {
        return Err(HlError::invalid_order("hl_cancel_parent_currency_mismatch"));
    }
    let (vendor_id, accepted_qty) = match &parent.state {
        LedgerState::Accepted {
            vendor_id,
            accepted_qty,
            ..
        } => (vendor_id.as_str(), accepted_qty),
        LedgerState::Sending
        | LedgerState::NotSent { .. }
        | LedgerState::Rejected { .. }
        | LedgerState::Unknown { .. } => {
            return Err(HlError::invalid_order("hl_cancel_parent_not_accepted"));
        }
    };
    match target {
        CancelTargetMatch::Oid(oid) => {
            if vendor_id != oid.to_string() {
                return Err(HlError::invalid_order("hl_cancel_parent_oid_mismatch"));
            }
        }
        CancelTargetMatch::Cloid(cloid) => {
            if hl_normalize_cloid(&parent.client_order_id)? != cloid {
                return Err(HlError::invalid_order("hl_cancel_parent_cloid_mismatch"));
            }
        }
    }
    let remaining_str = match &parent.reconciled {
        Some(rec) => {
            if rec.status == ReconcileStatus::Closed {
                return Err(HlError::invalid_order("hl_cancel_parent_already_closed"));
            }
            rec.open_remaining.value()
        }
        None => accepted_qty.value(),
    };
    let remaining_dec = parse_strict_decimal(&remaining_str)
        .filter(|&v| v > Decimal::ZERO)
        .ok_or_else(|| HlError::invalid_order("hl_cancel_parent_zero_remaining"))?;
    // The wire action names only the order, so the exchange always cancels the whole remainder.
    if cancel_dec != remaining_dec {
        return Err(HlError::invalid_order(
            "hl_cancel_requires_full_parent_remaining",
        ));
    }
    Ok(())
}
