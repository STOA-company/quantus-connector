//! Expiry of unlinked sending intents, matching the store's 120-second default lease.
use qb_types::time::UtcInstant;
use quantus_connector::{IntentKey, LedgerState};

use super::LedgerInner;

pub(super) fn expire_account(
    inner: &mut LedgerInner,
    account: &str,
    now: UtcInstant,
) -> Vec<IntentKey> {
    let mut linked: Vec<_> = inner
        .links
        .values()
        .filter(|l| {
            l.cancel_key.account_id == account
                && l.link_state == quantus_connector::CancelLinkState::Sending
                && l.lease_until.is_some_and(|t| t.utc() <= now.utc())
        })
        .map(|l| (l.lease_until.map(|t| t.utc()), l.cancel_key.clone()))
        .collect();
    linked.sort();
    let mut result = Vec::new();
    for (_, key) in linked {
        if let Some(link) = inner.links.get_mut(&key) {
            link.link_state = quantus_connector::CancelLinkState::Sent;
            link.lease_until = None;
        }
        if let Some(record) = inner.records.get_mut(&key) {
            if matches!(record.state, LedgerState::Sending) {
                record.state = LedgerState::Unknown {
                    reason: "sending_lease_expired".to_owned(),
                    observed_at: now,
                };
            }
        }
        result.push(key);
    }
    let Some(cutoff) = now.checked_sub_secs(120) else {
        return result;
    };
    let mut expired: Vec<(UtcInstant, IntentKey)> = inner
        .claimed_at
        .iter()
        .filter(|(key, claimed)| {
            key.account_id == account
                && claimed.utc() <= cutoff.utc()
                && !inner.links.contains_key(*key)
        })
        .filter(|(key, _)| {
            inner
                .records
                .get(*key)
                .is_some_and(|record| matches!(record.state, LedgerState::Sending))
        })
        .map(|(key, claimed)| (*claimed, key.clone()))
        .collect();
    expired.sort_by(|a, b| a.0.utc().cmp(&b.0.utc()).then_with(|| a.1.cmp(&b.1)));
    for (_, key) in expired {
        result.push(key.clone());
        if let Some(record) = inner.records.get_mut(&key) {
            record.state = LedgerState::Unknown {
                reason: "sending_lease_expired".to_owned(),
                observed_at: now,
            };
        }
    }
    result
}
