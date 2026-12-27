//! Attributes only explicit Meritz cancellation rows to their durable per-cancel links.
use rust_decimal::Decimal;

use super::{
    order_ledger::{parse_meritz_cancel_client_order_id, MERITZ_CANCEL_VENDOR_ID_PREFIX},
    parse::{currency_for_market, parse_meritz_order_no_str},
    read_orders_children::MERITZ_US_AUTO_CANCEL_ID,
    reconcile_snapshot::ledger_qty,
    types::MeritzReconcileTarget,
};
use crate::{
    CancelAttributionMode, CancelLedgerPort, CancelLinkRecord, CancelLinkState, LedgerRecord,
    LedgerState, Market, ReconcileSnapshot, ReconcileStatus,
};

pub(super) fn validate_cancel_link(
    target: &MeritzReconcileTarget,
    record: &LedgerRecord,
    link: &CancelLinkRecord,
    target_no: u64,
    market: Market,
) -> Result<(), String> {
    if link.cancel_key != target.intent_key
        || link.parent_key == link.cancel_key
        || link.parent_key.account_id != link.cancel_key.account_id
        || link.attribution_mode != CancelAttributionMode::PerCancel
        || link.requested_cancel_qty != record.requested_qty
        || target
            .original_intent_key
            .as_ref()
            .is_some_and(|key| *key != link.parent_key)
    {
        return Err("meritz_reconcile_cancel_link_mismatch".to_owned());
    }
    if parse_meritz_cancel_client_order_id(&record.client_order_id).map(|(no, _)| no)
        != Some(target_no)
    {
        return Err("meritz_reconcile_order_id_mismatch".to_owned());
    }
    if record.order_currency != currency_for_market(market)? {
        return Err("meritz_reconcile_currency_mismatch".to_owned());
    }
    if !matches!(
        record.state,
        LedgerState::Accepted { .. } | LedgerState::Unknown { .. }
    ) || matches!(
        link.link_state,
        CancelLinkState::Sending | CancelLinkState::VoidNotSent
    ) {
        return Err("meritz_reconcile_non_reconcilable_state".to_owned());
    }
    Ok(())
}

pub(super) fn select_cancel_evidence(
    link: &CancelLinkRecord,
    cancel: &LedgerRecord,
    parent: &LedgerRecord,
    snapshot: &ReconcileSnapshot,
) -> Result<Option<String>, String> {
    if let LedgerState::Accepted {
        vendor_id,
        accepted_qty,
        ..
    } = &cancel.state
    {
        let (_, id) = vendor_id
            .strip_prefix(MERITZ_CANCEL_VENDOR_ID_PREFIX)
            .and_then(parse_meritz_order_no_str)
            .ok_or_else(|| "meritz_reconcile_invalid_cancel_vendor_id".to_owned())?;
        if link
            .broker_cancel_id
            .as_ref()
            .is_some_and(|existing| existing != &id)
        {
            return Err("meritz_reconcile_cancel_id_mismatch".to_owned());
        }
        if let Some(event) = snapshot.cancels.get(&id) {
            if ledger_qty(&event.qty, "cancel_qty")?
                > ledger_qty(accepted_qty, "accepted_cancel_qty")?
            {
                return Err("meritz_reconcile_cancel_qty_mismatch".to_owned());
            }
            return Ok(Some(id));
        }
        return Ok(None);
    }
    if let Some(id) = &link.broker_cancel_id {
        return Ok(Some(id.clone()));
    }
    // An unacknowledged cancel needs an explicit, unique increase over recorded parent evidence.
    let Some(previous) = &parent.reconciled else {
        return Ok(None);
    };
    let requested = ledger_qty(&cancel.requested_qty, "requested_cancel_qty")?;
    let increase = ledger_qty(&snapshot.confirmed_cancelled, "cancelled_qty")?
        - ledger_qty(&previous.confirmed_cancelled, "prior_cancelled_qty")?;
    let mut fresh = snapshot.cancels.values().filter(|event| {
        event.cancel_id != MERITZ_US_AUTO_CANCEL_ID
            && !previous.cancels.contains_key(&event.cancel_id)
    });
    if let (Some(event), None) = (fresh.next(), fresh.next()) {
        if increase == requested && ledger_qty(&event.qty, "cancel_qty")? == requested {
            return Ok(Some(event.cancel_id.clone()));
        }
    }
    Ok(None)
}

pub(super) async fn attribute_cancel(
    ledger: &(impl CancelLedgerPort + ?Sized),
    mut link: CancelLinkRecord,
    snapshot: &ReconcileSnapshot,
    id: Option<&str>,
) -> Result<(), String> {
    let cancel_key = link.cancel_key.clone();
    if link.link_state == CancelLinkState::SupersededParentClosed {
        return Ok(());
    }
    if let Some(id) = id {
        link = ledger
            .consume_cancel(&cancel_key, Some(id))
            .await
            .map_err(|err| format!("meritz_cancel_reconcile_attribution_failed:{}", err.reason))?;
    }
    if link.link_state == CancelLinkState::Consumed {
        return Ok(());
    }
    if snapshot.status != ReconcileStatus::Closed
        || ledger_qty(&snapshot.open_remaining, "open_remaining")? != Decimal::ZERO
    {
        return Err("meritz_reconcile_cancel_not_confirmed".to_owned());
    }
    if let Err(err) = ledger.close_cancel_parent_closed(&cancel_key).await {
        // Another reconciler may have completed the same transition.
        let current = ledger.load_cancel_link(&cancel_key).await.ok().flatten();
        if current.is_some_and(|l| {
            l.link_state == CancelLinkState::SupersededParentClosed
                || (l.link_state == CancelLinkState::Consumed
                    && l.broker_cancel_id.as_deref() == id)
        }) {
            return Ok(());
        }
        return Err(format!(
            "meritz_cancel_reconcile_close_failed:{}",
            err.reason
        ));
    }
    Ok(())
}
