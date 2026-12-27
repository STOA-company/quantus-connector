//! Attribution for the single cancel supported by one order.
use qb_types::{time::UtcInstant, Qty};
use rust_decimal::Decimal;

use super::ledger::{amount, invalid, InMemoryLedger, ATTEMPT};
use crate::{
    CancelAttributionMode, CancelClaimRequest, CancelLedgerPort, CancelLinkRecord, CancelLinkState,
    ClaimDecision, IntentKey, LedgerError, LedgerState, MarkCancelSentRequest, ReconcileStatus,
    DEFAULT_CANCEL_LEASE_SECS,
};

impl CancelLedgerPort for InMemoryLedger {
    async fn claim_cancel_sending(
        &self,
        request: &CancelClaimRequest,
    ) -> Result<ClaimDecision, LedgerError> {
        let claim = &request.claim;
        let mut ledger = self.lock()?;
        if let Some(link) = &ledger.cancel {
            if link.cancel_key != claim.intent_key
                || link.parent_key != request.parent_key
                || link.attribution_mode != request.attribution_mode
            {
                return Err(invalid());
            }
            return ledger.claim(claim);
        }
        if request.parent_key == claim.intent_key
            || request.parent_key.account_id != claim.intent_key.account_id
            || !ledger
                .records
                .get(&request.parent_key)
                .is_some_and(|r| matches!(r.state, LedgerState::Accepted { .. }))
        {
            return Err(invalid());
        }
        let lease = request.lease_secs.unwrap_or(DEFAULT_CANCEL_LEASE_SECS);
        let seconds = i64::try_from(lease).map_err(|_| invalid())?;
        let lease_until = claim
            .claimed_at
            .checked_sub_secs(-seconds)
            .ok_or_else(invalid)?;
        let link = CancelLinkRecord {
            cancel_key: claim.intent_key.clone(),
            parent_key: request.parent_key.clone(),
            attribution_mode: request.attribution_mode,
            requested_cancel_qty: claim.requested_qty.clone(),
            broker_cancel_id: None,
            consumed_qty: Qty::parse("0").map_err(|_| invalid())?,
            link_state: CancelLinkState::Sending,
            lease_until: Some(lease_until),
            closed_evidence: None,
        };
        let decision = ledger.claim(claim)?;
        if matches!(decision, ClaimDecision::Claimed { .. }) {
            ledger.cancel = Some(link);
        }
        Ok(decision)
    }

    async fn mark_cancel_sent(
        &self,
        key: &IntentKey,
        input: &MarkCancelSentRequest,
    ) -> Result<CancelLinkRecord, LedgerError> {
        let mut ledger = self.lock()?;
        let mut link = ledger.take_link(key)?;
        if link.link_state != CancelLinkState::Sending
            || link.requested_cancel_qty != input.accepted_qty
        {
            return Err(invalid());
        }
        let record = ledger.sending(key, input.attempt_id)?;
        record.state = LedgerState::Accepted {
            vendor_id: input.vendor_id.clone(),
            accepted_qty: input.accepted_qty.clone(),
            observed_at: input.observed_at,
        };
        link.link_state = CancelLinkState::Sent;
        link.lease_until = None;
        ledger.cancel = Some(link.clone());
        Ok(link)
    }

    async fn consume_cancel(
        &self,
        key: &IntentKey,
        broker_cancel_id: Option<&str>,
    ) -> Result<CancelLinkRecord, LedgerError> {
        let mut ledger = self.lock()?;
        let mut link = ledger.take_link(key)?;
        if !matches!(
            link.link_state,
            CancelLinkState::Sent | CancelLinkState::Consumed
        ) {
            return Err(invalid());
        }
        let parent = ledger.parent_snapshot(&link)?;
        let cap = amount(&link.requested_cancel_qty)?;
        let total = amount(&parent.confirmed_cancelled)?;
        let consumed = match (link.attribution_mode, broker_cancel_id) {
            (CancelAttributionMode::Cumulative, None) => total.min(cap),
            (CancelAttributionMode::PerCancel, Some(id)) => {
                if link
                    .broker_cancel_id
                    .as_deref()
                    .is_some_and(|old| old != id)
                {
                    return Err(invalid());
                }
                let event = parent.cancels.get(id).ok_or_else(invalid)?;
                link.broker_cancel_id = Some(id.to_owned());
                amount(&event.qty)?
            }
            _ => return Err(invalid()),
        };
        if consumed > cap || consumed > total || consumed < amount(&link.consumed_qty)? {
            return Err(invalid());
        }
        link.consumed_qty = Qty::parse(&consumed.to_string()).map_err(|_| invalid())?;
        if consumed == cap {
            link.link_state = CancelLinkState::Consumed;
        }
        ledger.cancel = Some(link.clone());
        Ok(link)
    }

    async fn close_cancel_parent_closed(
        &self,
        key: &IntentKey,
    ) -> Result<CancelLinkRecord, LedgerError> {
        let mut ledger = self.lock()?;
        let mut link = ledger.take_link(key)?;
        let snapshot = ledger.parent_snapshot(&link)?;
        if link.link_state != CancelLinkState::Sent
            || snapshot.status != ReconcileStatus::Closed
            || amount(&snapshot.open_remaining)? != Decimal::ZERO
        {
            return Err(invalid());
        }
        link.link_state = CancelLinkState::SupersededParentClosed;
        link.closed_evidence = Some("parent_closed".to_owned());
        ledger.cancel = Some(link.clone());
        Ok(link)
    }

    async fn expire_stale_sending_for_account(
        &self,
        account: &str,
        now: UtcInstant,
    ) -> Result<Vec<IntentKey>, LedgerError> {
        let mut ledger = self.lock()?;
        let Some(link) = ledger.cancel.as_ref().filter(|link| {
            link.cancel_key.account_id == account
                && link.link_state == CancelLinkState::Sending
                && link
                    .lease_until
                    .is_some_and(|expiry| expiry.utc() <= now.utc())
        }) else {
            return Ok(Vec::new());
        };
        let mut link = link.clone();
        let record = ledger.sending(&link.cancel_key, ATTEMPT)?;
        record.state = LedgerState::Unknown {
            reason: "cancel_lease_elapsed".to_owned(),
            observed_at: now,
        };
        link.link_state = CancelLinkState::Sent;
        link.lease_until = None;
        let expired = vec![link.cancel_key.clone()];
        ledger.cancel = Some(link);
        Ok(expired)
    }

    async fn load_cancel_link(
        &self,
        key: &IntentKey,
    ) -> Result<Option<CancelLinkRecord>, LedgerError> {
        Ok(self
            .lock()?
            .cancel
            .as_ref()
            .filter(|link| &link.cancel_key == key)
            .cloned())
    }
}
