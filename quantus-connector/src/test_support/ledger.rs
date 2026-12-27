//! In-memory ledger for one order and its optional cancel.
use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard},
};

use qb_types::Qty;
use rust_decimal::Decimal;

use crate::{
    AttemptOutcome, CancelLinkRecord, CancelLinkState, ClaimDecision, ClaimRequest, IntentKey,
    LedgerError, LedgerRecord, LedgerState, OrderLedgerPort, ReconcileSnapshot,
};

pub(super) const ATTEMPT: u64 = 1;
pub(super) const GENERATION: u64 = 1;

#[derive(Default)]
pub(crate) struct InMemoryLedger(Mutex<Ledger>);

#[derive(Default)]
pub(super) struct Ledger {
    pub(super) records: BTreeMap<IntentKey, LedgerRecord>,
    pub(super) cancel: Option<CancelLinkRecord>,
}

pub(super) fn invalid() -> LedgerError {
    LedgerError::new("invalid ledger transition")
}

pub(super) fn amount(qty: &Qty) -> Result<Decimal, LedgerError> {
    Decimal::from_str_exact(&qty.value()).map_err(|_| invalid())
}

impl InMemoryLedger {
    pub(super) fn lock(&self) -> Result<MutexGuard<'_, Ledger>, LedgerError> {
        self.0.lock().map_err(|_| invalid())
    }
}

impl Ledger {
    pub(super) fn claim(&mut self, req: &ClaimRequest) -> Result<ClaimDecision, LedgerError> {
        if req.generation != GENERATION {
            return Ok(ClaimDecision::GenerationMismatch {
                expected: GENERATION,
                actual: req.generation,
            });
        }
        if let Some(found) = self.records.get(&req.intent_key) {
            return Ok(if req.fingerprint == found.fingerprint {
                ClaimDecision::AlreadyClaimed(Box::new(found.clone()))
            } else {
                ClaimDecision::Conflict {
                    existing_fingerprint: found.fingerprint.clone(),
                }
            });
        }
        if self.records.values().any(|record| {
            matches!(
                record.state,
                LedgerState::Sending | LedgerState::Unknown { .. }
            ) || record.client_order_id == req.client_order_id
        }) {
            return Err(invalid());
        }
        self.records.insert(
            req.intent_key.clone(),
            LedgerRecord {
                intent_key: req.intent_key.clone(),
                fingerprint: req.fingerprint.clone(),
                client_order_id: req.client_order_id.clone(),
                requested_qty: req.requested_qty.clone(),
                order_currency: req.order_currency.clone(),
                generation: GENERATION,
                attempt_id: ATTEMPT,
                state: LedgerState::Sending,
                reconciled: None,
            },
        );
        Ok(ClaimDecision::Claimed {
            attempt_id: ATTEMPT,
        })
    }

    pub(super) fn sending(
        &mut self,
        key: &IntentKey,
        attempt: u64,
    ) -> Result<&mut LedgerRecord, LedgerError> {
        self.records
            .get_mut(key)
            .filter(|r| r.attempt_id == attempt && matches!(r.state, LedgerState::Sending))
            .ok_or_else(invalid)
    }

    pub(super) fn take_link(&self, key: &IntentKey) -> Result<CancelLinkRecord, LedgerError> {
        self.cancel
            .as_ref()
            .filter(|link| &link.cancel_key == key)
            .cloned()
            .ok_or_else(invalid)
    }

    pub(super) fn parent_snapshot(
        &self,
        link: &CancelLinkRecord,
    ) -> Result<&ReconcileSnapshot, LedgerError> {
        self.records
            .get(&link.parent_key)
            .and_then(|r| r.reconciled.as_ref())
            .ok_or_else(invalid)
    }
}

impl OrderLedgerPort for InMemoryLedger {
    async fn claim_sending(&self, request: &ClaimRequest) -> Result<ClaimDecision, LedgerError> {
        self.lock()?.claim(request)
    }

    async fn record_outcome(
        &self,
        key: &IntentKey,
        attempt: u64,
        outcome: &AttemptOutcome,
    ) -> Result<LedgerRecord, LedgerError> {
        let mut ledger = self.lock()?;
        let rec = ledger.sending(key, attempt)?;
        rec.state = match outcome {
            AttemptOutcome::NotSent {
                reason,
                observed_at,
            } => LedgerState::NotSent {
                reason: reason.clone(),
                observed_at: *observed_at,
            },
            AttemptOutcome::Rejected {
                reason,
                observed_at,
            } => LedgerState::Rejected {
                reason: reason.clone(),
                observed_at: *observed_at,
            },
            AttemptOutcome::Accepted {
                vendor_id,
                accepted_qty,
                observed_at,
            } => LedgerState::Accepted {
                vendor_id: vendor_id.clone(),
                accepted_qty: accepted_qty.clone(),
                observed_at: *observed_at,
            },
            AttemptOutcome::Unknown {
                reason,
                observed_at,
            } => LedgerState::Unknown {
                reason: reason.clone(),
                observed_at: *observed_at,
            },
        };
        let result = rec.clone();
        if let Some(link) = ledger
            .cancel
            .as_mut()
            .filter(|link| &link.cancel_key == key)
        {
            link.link_state = match outcome {
                AttemptOutcome::NotSent { .. } | AttemptOutcome::Rejected { .. } => {
                    CancelLinkState::VoidNotSent
                }
                AttemptOutcome::Accepted { .. } | AttemptOutcome::Unknown { .. } => {
                    CancelLinkState::Sent
                }
            };
            link.lease_until = None;
        }
        Ok(result)
    }

    async fn load_record(&self, key: &IntentKey) -> Result<Option<LedgerRecord>, LedgerError> {
        Ok(self.lock()?.records.get(key).cloned())
    }

    async fn save_reconcile(
        &self,
        key: &IntentKey,
        snapshot: &ReconcileSnapshot,
    ) -> Result<LedgerRecord, LedgerError> {
        let mut ledger = self.lock()?;
        let record = ledger.records.get_mut(key).ok_or_else(invalid)?;
        if snapshot.account_id != key.account_id
            || snapshot.client_order_id != record.client_order_id
        {
            return Err(invalid());
        }
        let LedgerState::Accepted {
            vendor_id,
            accepted_qty,
            ..
        } = &record.state
        else {
            return Err(invalid());
        };
        if snapshot.vendor_id != *vendor_id
            || snapshot.accepted_qty != *accepted_qty
            || !conserved(snapshot)?
        {
            return Err(invalid());
        }
        if let Some(old) = &record.reconciled {
            if amount(&snapshot.cumulative_filled)? < amount(&old.cumulative_filled)?
                || amount(&snapshot.confirmed_cancelled)? < amount(&old.confirmed_cancelled)?
                || amount(&snapshot.open_remaining)? > amount(&old.open_remaining)?
                || snapshot.last_observed_at.utc() < old.last_observed_at.utc()
            {
                return Err(invalid());
            }
        }
        record.reconciled = Some(snapshot.clone());
        Ok(record.clone())
    }
}

pub(super) fn conserved(snapshot: &ReconcileSnapshot) -> Result<bool, LedgerError> {
    let filled = amount(&snapshot.cumulative_filled)?;
    let cancelled = amount(&snapshot.confirmed_cancelled)?;
    let remaining = amount(&snapshot.open_remaining)?;
    let accepted = amount(&snapshot.accepted_qty)?;
    let sum = filled
        .checked_add(cancelled)
        .and_then(|sum| sum.checked_add(remaining));
    Ok([filled, cancelled, remaining]
        .iter()
        .all(|value| *value >= Decimal::ZERO)
        && sum == Some(accepted))
}
