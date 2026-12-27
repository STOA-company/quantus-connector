//! Attribution and parent-close operations.
use super::*;
use rust_decimal::Decimal;
use std::str::FromStr;

pub(super) fn decimal(q: &Qty) -> Result<Decimal, LedgerError> {
    Decimal::from_str(&q.value()).map_err(|_| err(CONFLICT))
}
fn qty(d: Decimal) -> Result<Qty, LedgerError> {
    Qty::parse(&d.to_string()).map_err(|_| err(CONFLICT))
}
fn stamp(t: UtcInstant) -> String {
    let s = t.rfc3339_utc();
    format!("{}Z", s.chars().take(26).collect::<String>())
}
fn checked_link(inner: &LedgerInner, key: &IntentKey) -> Result<CancelLinkRecord, LedgerError> {
    validate_key(key)?;
    let r = inner.records.get(key).ok_or_else(|| err(NOT_FOUND))?;
    let l = inner.links.get(key).ok_or_else(|| err(NOT_FOUND))?;
    if !matches!(
        r.state,
        LedgerState::Accepted { .. } | LedgerState::Unknown { .. }
    ) || matches!(
        l.link_state,
        CancelLinkState::Sending
            | CancelLinkState::SupersededParentClosed
            | CancelLinkState::VoidNotSent
    ) {
        return Err(err(STATE));
    }
    Ok(l.clone())
}
fn per_cancel(
    inner: &mut LedgerInner,
    link: &CancelLinkRecord,
    cid: &str,
) -> Result<(), LedgerError> {
    if inner.links.values().any(|l| {
        l.parent_key == link.parent_key
            && l.cancel_key != link.cancel_key
            && l.broker_cancel_id.as_deref() == Some(cid)
    }) {
        return Err(err(CONFLICT));
    }
    let parent = inner
        .records
        .get(&link.parent_key)
        .and_then(|r| r.reconciled.as_ref());
    let consumed = parent
        .and_then(|p| p.cancels.get(cid))
        .map(|c| c.qty.clone())
        .ok_or_else(|| err(CONFLICT))?;
    let total = inner
        .links
        .values()
        .filter(|l| l.parent_key == link.parent_key && l.cancel_key != link.cancel_key)
        .try_fold(Decimal::ZERO, |sum, l| {
            Ok::<_, LedgerError>(sum + decimal(&l.consumed_qty)?)
        })?
        + decimal(&consumed)?;
    if decimal(&consumed)? > decimal(&link.requested_cancel_qty)?
        || parent.is_none_or(|p| decimal(&p.confirmed_cancelled).map_or(true, |v| total > v))
    {
        return Err(err(CONFLICT));
    }
    let l = inner
        .links
        .get_mut(&link.cancel_key)
        .ok_or_else(|| err(NOT_FOUND))?;
    l.broker_cancel_id = Some(cid.to_owned());
    l.consumed_qty = consumed;
    if decimal(&l.consumed_qty)? == decimal(&l.requested_cancel_qty)? {
        l.link_state = CancelLinkState::Consumed;
        l.closed_evidence = Some(format!(
            "per_cancel:broker_cancel_id={cid}:consumed_qty={}",
            l.requested_cancel_qty.value()
        ));
    }
    Ok(())
}
fn cumulative(inner: &mut LedgerInner, link: &CancelLinkRecord) -> Result<(), LedgerError> {
    let p = inner
        .records
        .get(&link.parent_key)
        .and_then(|r| r.reconciled.clone())
        .ok_or_else(|| err(NOT_FOUND))?;
    let mut ordered: Vec<_> = inner
        .links
        .values()
        .filter(|l| l.parent_key == link.parent_key && l.link_state == CancelLinkState::Sent)
        .filter_map(|l| {
            inner
                .claimed_at
                .get(&l.cancel_key)
                .map(|t| (t.utc(), l.cancel_key.clone()))
        })
        .collect();
    ordered.sort();
    for (_, key) in ordered {
        let total = inner
            .links
            .values()
            .filter(|l| l.parent_key == link.parent_key)
            .try_fold(Decimal::ZERO, |sum, l| {
                Ok::<_, LedgerError>(sum + decimal(&l.consumed_qty)?)
            })?;
        let l = inner.links.get_mut(&key).ok_or_else(|| err(NOT_FOUND))?;
        let current = decimal(&l.consumed_qty)?;
        let requested = decimal(&l.requested_cancel_qty)?;
        let delta = (decimal(&p.confirmed_cancelled)? - total)
            .min(requested - current)
            .max(Decimal::ZERO);
        if delta > Decimal::ZERO {
            l.consumed_qty = qty(current + delta)?;
            if current + delta == requested {
                l.link_state = CancelLinkState::Consumed;
                l.closed_evidence = Some(format!(
                    "cumulative:parent_cancelled_qty={}:consumed_qty={}:last_observed_at={}",
                    p.confirmed_cancelled.value(),
                    l.consumed_qty.value(),
                    stamp(p.last_observed_at)
                ));
            }
        }
        if key == link.cancel_key {
            break;
        }
    }
    Ok(())
}
pub(super) fn consume(
    inner: &mut LedgerInner,
    key: &IntentKey,
    cid: Option<&str>,
) -> Result<CancelLinkRecord, LedgerError> {
    validate_key(key)?;
    if cid.is_some_and(|c| !reconcile::is_clean_nonempty(c)) {
        return Err(invalid("broker_cancel_id"));
    }
    let link = checked_link(inner, key)?;
    if link.link_state == CancelLinkState::Consumed {
        match link.attribution_mode {
            CancelAttributionMode::PerCancel if cid != link.broker_cancel_id.as_deref() => {
                return Err(err(CONFLICT))
            }
            CancelAttributionMode::Cumulative if cid.is_some() => {
                return Err(invalid("cumulative_forbids_broker_cancel_id"))
            }
            CancelAttributionMode::PerCancel | CancelAttributionMode::Cumulative => {
                return Ok(link)
            }
        }
    }
    match link.attribution_mode {
        CancelAttributionMode::PerCancel => {
            let id = cid.ok_or_else(|| invalid("broker_cancel_id_required"))?;
            if let Some(existing) = &link.broker_cancel_id {
                if existing != id {
                    return Err(err(CONFLICT));
                }
            } else {
                per_cancel(inner, &link, id)?;
            }
        }
        CancelAttributionMode::Cumulative => {
            if cid.is_some() {
                return Err(invalid("cumulative_forbids_broker_cancel_id"));
            }
            cumulative(inner, &link)?;
        }
    }
    inner.links.get(key).cloned().ok_or_else(|| err(NOT_FOUND))
}
pub(super) fn close(
    inner: &mut LedgerInner,
    key: &IntentKey,
) -> Result<CancelLinkRecord, LedgerError> {
    let link = checked_link(inner, key)?;
    if link.link_state != CancelLinkState::Sent {
        return Err(err(STATE));
    }
    let parent = inner
        .records
        .get(&link.parent_key)
        .and_then(|r| r.reconciled.clone())
        .ok_or_else(|| err(STATE))?;
    if parent.status != quantus_connector::ReconcileStatus::Closed
        || decimal(&parent.open_remaining)? != Decimal::ZERO
    {
        return Err(err(STATE));
    }
    match link.attribution_mode {
        CancelAttributionMode::Cumulative => cumulative(inner, &link)?,
        CancelAttributionMode::PerCancel => {
            if link.broker_cancel_id.is_none() {
                if let Some(LedgerState::Accepted { vendor_id, .. }) =
                    inner.records.get(key).map(|r| &r.state)
                {
                    let id = vendor_id.clone();
                    if parent.cancels.contains_key(&id)
                        && !inner.links.values().any(|l| {
                            l.parent_key == link.parent_key
                                && l.broker_cancel_id.as_deref() == Some(&id)
                        })
                    {
                        per_cancel(inner, &link, &id)?;
                    }
                }
            }
        }
    }
    let l = inner.links.get_mut(key).ok_or_else(|| err(NOT_FOUND))?;
    if l.link_state == CancelLinkState::Sent {
        l.link_state = CancelLinkState::SupersededParentClosed;
        l.closed_evidence = Some(format!(
            "parent_closed:last_observed_at={}:filled_qty={}:cancelled_qty={}",
            stamp(parent.last_observed_at),
            parent.cumulative_filled.value(),
            parent.confirmed_cancelled.value()
        ));
    }
    Ok(l.clone())
}
