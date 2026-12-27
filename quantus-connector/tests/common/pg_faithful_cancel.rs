//! Cancellation links over the shared in-memory ledger.
#[path = "pg_faithful_cancel_ops.rs"]
mod ops;
use super::{count_unresolved_unknowns, expiry, reconcile, LedgerInner, PgFaithfulTestLedger};
use qb_types::{time::UtcInstant, Qty};
use quantus_connector::{
    CancelAttributionMode, CancelClaimRequest, CancelLedgerPort, CancelLinkRecord, CancelLinkState,
    ClaimDecision, IntentKey, LedgerError, LedgerRecord, LedgerState, MarkCancelSentRequest,
};

fn err(s: &str) -> LedgerError {
    LedgerError::new(s)
}
const NOT_FOUND: &str = "order intent not found";
const STATE: &str = "order intent already finalized";
const CONFLICT: &str = "reconcile monotonicity or event conflict";
fn validate_key(key: &IntentKey) -> Result<(), LedgerError> {
    reconcile::validate_intent_key(key).map_err(|_| invalid("intent_key"))
}
fn invalid(s: &str) -> LedgerError {
    err(&format!("invalid order ledger input: {s}"))
}

pub(super) fn void_on_resolution(
    inner: &mut LedgerInner,
    key: &IntentKey,
    kind: &str,
) -> Result<(), LedgerError> {
    if matches!(kind, "confirmed_not_sent" | "confirmed_rejected") {
        if let Some(link) = inner.links.get_mut(key) {
            if !matches!(
                link.link_state,
                CancelLinkState::Sending | CancelLinkState::Sent
            ) || link.broker_cancel_id.is_some()
                || link.consumed_qty.value() != "0"
            {
                return Err(err(STATE));
            }
            link.link_state = CancelLinkState::VoidNotSent;
            link.lease_until = None;
            link.closed_evidence = Some(format!("unknown_resolved:{kind}:test:test"));
        }
    }
    Ok(())
}

pub(super) fn finalize_outcome(
    inner: &mut LedgerInner,
    key: &IntentKey,
    outcome: &quantus_connector::AttemptOutcome,
) {
    if let Some(link) = inner.links.get_mut(key) {
        match outcome {
            quantus_connector::AttemptOutcome::NotSent { reason, .. }
            | quantus_connector::AttemptOutcome::Rejected { reason, .. } => {
                let state = if matches!(outcome, quantus_connector::AttemptOutcome::NotSent { .. })
                {
                    "not_sent"
                } else {
                    "rejected"
                };
                link.link_state = CancelLinkState::VoidNotSent;
                link.lease_until = None;
                link.closed_evidence = Some(format!("{state}:{reason}"));
            }
            quantus_connector::AttemptOutcome::Accepted { .. }
            | quantus_connector::AttemptOutcome::Unknown { .. } => {
                if link.link_state == CancelLinkState::Sending {
                    link.link_state = CancelLinkState::Sent;
                    link.lease_until = None;
                }
            }
        }
    }
}

fn validate_claim(request: &CancelClaimRequest) -> Result<UtcInstant, LedgerError> {
    let c = &request.claim;
    if i64::try_from(c.generation).is_err() {
        return Err(err("overflow_generation"));
    }
    validate_key(&c.intent_key)?;
    if !reconcile::is_clean_nonempty(&c.client_order_id)
        || !reconcile::is_clean_nonempty(c.order_currency.as_str())
    {
        return Err(invalid("client_order_id_or_currency"));
    }
    validate_key(&request.parent_key)?;
    if ops::decimal(&c.requested_qty)? <= rust_decimal::Decimal::ZERO {
        return Err(invalid("requested_cancel_qty"));
    }
    if c.intent_key.account_id != request.parent_key.account_id {
        return Err(err("reconcile account mismatch"));
    }
    if c.intent_key == request.parent_key {
        return Err(invalid("self_cancel_link"));
    }
    let lease =
        i64::try_from(request.lease_secs.unwrap_or(120)).map_err(|_| err("overflow_lease_secs"))?;
    if !(1..=600).contains(&lease) {
        return Err(invalid("lease_secs"));
    }
    let until = c
        .claimed_at
        .utc()
        .checked_add(time::Duration::seconds(lease))
        .and_then(|t| UtcInstant::from_offset(t).ok())
        .ok_or_else(|| invalid("lease_secs"))?;
    Ok(until)
}

fn insert_link(
    inner: &mut LedgerInner,
    request: &CancelClaimRequest,
    until: UtcInstant,
) -> Result<(), LedgerError> {
    let c = &request.claim;
    inner.claimed_at.insert(c.intent_key.clone(), c.claimed_at);
    inner.records.insert(
        c.intent_key.clone(),
        LedgerRecord {
            intent_key: c.intent_key.clone(),
            fingerprint: c.fingerprint.clone(),
            client_order_id: c.client_order_id.clone(),
            requested_qty: c.requested_qty.clone(),
            order_currency: c.order_currency.clone(),
            generation: c.generation,
            attempt_id: 1,
            state: LedgerState::Sending,
            reconciled: None,
        },
    );
    inner.links.insert(
        c.intent_key.clone(),
        CancelLinkRecord {
            cancel_key: c.intent_key.clone(),
            parent_key: request.parent_key.clone(),
            attribution_mode: request.attribution_mode,
            requested_cancel_qty: c.requested_qty.clone(),
            broker_cancel_id: None,
            consumed_qty: Qty::parse("0").map_err(|_| err(CONFLICT))?,
            link_state: CancelLinkState::Sending,
            lease_until: Some(until),
            closed_evidence: None,
        },
    );
    Ok(())
}

impl CancelLedgerPort for PgFaithfulTestLedger {
    async fn claim_cancel_sending(
        &self,
        request: &CancelClaimRequest,
    ) -> Result<ClaimDecision, LedgerError> {
        let until = validate_claim(request)?;
        let c = &request.claim;
        let mut inner = self.lock()?;
        let Some(&expected) = inner.account_generations.get(&c.intent_key.account_id) else {
            return Err(err("account generation is not initialized"));
        };
        if expected != c.generation {
            return Ok(ClaimDecision::GenerationMismatch {
                expected,
                actual: c.generation,
            });
        }
        expiry::expire_account(&mut inner, &c.intent_key.account_id, c.claimed_at);
        if let Some(existing) = inner.records.get(&c.intent_key) {
            let matches = inner.links.get(&c.intent_key).is_some_and(|l| {
                l.parent_key == request.parent_key && l.attribution_mode == request.attribution_mode
            });
            return if existing.fingerprint != c.fingerprint || !matches {
                Ok(ClaimDecision::Conflict {
                    existing_fingerprint: existing.fingerprint.clone(),
                })
            } else {
                Ok(ClaimDecision::AlreadyClaimed(Box::new(existing.clone())))
            };
        }
        if count_unresolved_unknowns(&inner, &c.intent_key.account_id) > 0
            || inner.records.values().any(|r| {
                r.intent_key.account_id == c.intent_key.account_id
                    && matches!(r.state, LedgerState::Sending)
            })
        {
            return Err(err(
                "account frozen pending resolution of unknown order intent",
            ));
        }
        let parent = inner
            .records
            .get(&request.parent_key)
            .ok_or_else(|| err(NOT_FOUND))?;
        if !matches!(parent.state, LedgerState::Accepted { .. })
            || inner.links.contains_key(&request.parent_key)
        {
            return Err(err(STATE));
        }
        if inner.links.values().any(|l| {
            l.parent_key == request.parent_key && l.attribution_mode != request.attribution_mode
        }) {
            return Err(err(CONFLICT));
        }
        if inner
            .records
            .values()
            .any(|r| r.client_order_id == c.client_order_id)
        {
            return Err(err("order ledger database error"));
        }
        insert_link(&mut inner, request, until)?;
        Ok(ClaimDecision::Claimed { attempt_id: 1 })
    }
    async fn mark_cancel_sent(
        &self,
        key: &IntentKey,
        input: &MarkCancelSentRequest,
    ) -> Result<CancelLinkRecord, LedgerError> {
        if i64::try_from(input.attempt_id).is_err() {
            return Err(err("overflow_attempt_id"));
        }
        validate_key(key)?;
        if !reconcile::is_clean_nonempty(&input.vendor_id)
            || ops::decimal(&input.accepted_qty)? <= rust_decimal::Decimal::ZERO
        {
            return Err(invalid("mark_cancel_sent"));
        }
        let mut inner = self.lock()?;
        let record = inner.records.get(key).ok_or_else(|| err(NOT_FOUND))?;
        if record.attempt_id != input.attempt_id {
            return Err(err("attempt_id mismatch"));
        }
        let link = inner.links.get(key).ok_or_else(|| err(NOT_FOUND))?;
        if !matches!(record.state, LedgerState::Sending)
            || link.link_state != CancelLinkState::Sending
        {
            return Err(err(STATE));
        }
        if let Some(reason) = inner.fail_next_record_outcome.take() {
            return Err(LedgerError::new(reason));
        }
        if let Some(record) = inner.records.get_mut(key) {
            record.state = LedgerState::Accepted {
                vendor_id: input.vendor_id.clone(),
                accepted_qty: input.accepted_qty.clone(),
                observed_at: input.observed_at,
            };
        }
        let link = inner.links.get_mut(key).ok_or_else(|| err(NOT_FOUND))?;
        link.link_state = CancelLinkState::Sent;
        link.lease_until = None;
        Ok(link.clone())
    }
    async fn consume_cancel(
        &self,
        key: &IntentKey,
        cid: Option<&str>,
    ) -> Result<CancelLinkRecord, LedgerError> {
        let mut inner = self.lock()?;
        ops::consume(&mut inner, key, cid)
    }
    async fn close_cancel_parent_closed(
        &self,
        key: &IntentKey,
    ) -> Result<CancelLinkRecord, LedgerError> {
        let mut inner = self.lock()?;
        ops::close(&mut inner, key)
    }
    async fn expire_stale_sending_for_account(
        &self,
        account: &str,
        now: UtcInstant,
    ) -> Result<Vec<IntentKey>, LedgerError> {
        if !reconcile::is_clean_nonempty(account) {
            return Err(invalid("account_id"));
        }
        let mut inner = self.lock()?;
        Ok(expiry::expire_account(&mut inner, account, now))
    }
    async fn load_cancel_link(
        &self,
        key: &IntentKey,
    ) -> Result<Option<CancelLinkRecord>, LedgerError> {
        validate_key(key)?;
        Ok(self.lock()?.links.get(key).cloned())
    }
}
