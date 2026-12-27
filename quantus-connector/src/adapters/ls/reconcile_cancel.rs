//! Associate at most one exchange-confirmed child with each durable LS cancel link.
use crate::{
    adapters::ls::{
        parse::parse_positive_whole_qty, reconcile_eval::EvaluatedLsReconcile,
        reconcile_target::VerifiedCancel,
    },
    CancelLedgerPort, CancelLinkState, ReconcileSnapshot, ReconcileStatus,
};

const AMBIGUOUS: &str = "ls_unknown_cancel_evidence_ambiguous";
const NOT_CONFIRMED: &str = "ls_reconcile_cancel_not_confirmed";

pub(super) async fn attribute_cancel<L: CancelLedgerPort + ?Sized>(
    ledger: &L,
    cancel: &VerifiedCancel,
    parent: &ReconcileSnapshot,
    evaluated: &EvaluatedLsReconcile,
) -> Result<(), String> {
    let key = &cancel.link.cancel_key;
    let mut state = cancel.link.link_state;
    if state == CancelLinkState::SupersededParentClosed {
        return Ok(());
    }
    if let (Some(id), Some(prior)) = (&cancel.expected_id, &cancel.prior) {
        if prior.cancel_ids.contains(id) {
            return Err("ls_reconcile_cancel_id_predates_claim".to_owned());
        }
    }
    let parent_closed =
        parent.status == ReconcileStatus::Closed && parent.open_remaining.value() == "0";
    match matching_cancel_id(cancel, evaluated) {
        Ok(id) => {
            let link = ledger
                .consume_cancel(key, Some(id))
                .await
                .map_err(|err| format!("ls_reconcile_consume_cancel_failed:{}", err.reason))?;
            state = link.link_state;
        }
        Err(reason) if !parent_closed || state != CancelLinkState::Sent => {
            return Err(reason.to_owned());
        }
        Err(_) => {}
    }
    if state == CancelLinkState::Sent && parent_closed {
        if let Err(err) = ledger.close_cancel_parent_closed(key).await {
            // A concurrent reconciliation may have closed the same link first.
            let current = ledger.load_cancel_link(key).await.ok().flatten();
            if !current
                .is_some_and(|link| link.link_state == CancelLinkState::SupersededParentClosed)
            {
                return Err(format!("ls_reconcile_parent_close_failed:{}", err.reason));
            }
        }
    }
    Ok(())
}

fn matching_cancel_id<'a>(
    cancel: &VerifiedCancel,
    evaluated: &'a EvaluatedLsReconcile,
) -> Result<&'a str, &'static str> {
    if let Some(expected) = &cancel.expected_id {
        return evaluated
            .confirmed_cancels
            .iter()
            .find(|(id, _)| id == expected)
            .map(|(id, _)| id.as_str())
            .ok_or(NOT_CONFIRMED);
    }
    if evaluated.confirmed_cancels.is_empty() {
        return Err(NOT_CONFIRMED);
    }
    let prior = cancel.prior.as_ref().ok_or(AMBIGUOUS)?;
    let requested = parse_positive_whole_qty(&cancel.link.requested_cancel_qty, AMBIGUOUS)
        .map_err(|_| AMBIGUOUS)?;
    if evaluated.cancelled.checked_sub(prior.confirmed_cancelled) != Some(requested) {
        return Err(AMBIGUOUS);
    }
    let mut candidates = evaluated
        .confirmed_cancels
        .iter()
        .filter(|(id, _)| !prior.cancel_ids.contains(id));
    let (id, qty) = candidates.next().ok_or(AMBIGUOUS)?;
    if *qty != requested
        || candidates.next().is_some()
        || !prior.cancel_ids.iter().all(|id| {
            evaluated
                .confirmed_cancels
                .iter()
                .any(|(seen, _)| seen == id)
        })
    {
        return Err(AMBIGUOUS);
    }
    Ok(id)
}
