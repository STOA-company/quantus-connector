//! KB cumulative cancellation reconciliation backed by a durable parent link.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::kb::{
        env::{normalize_kb_symbol, validate_kb_read_scope},
        http::KbTransport,
        reconcile::{parse_nonneg_qty_u64, reconcile_kb_order},
        types::{KbCancelReconcileTarget, KbReconcileTarget},
    },
    core::{ConnectorError, Scope},
    reconcile::{ReconcileSnapshot, ReconcileStatus},
    CancelAttributionMode, CancelLedgerPort, CancelLinkState,
};

pub(crate) async fn reconcile_kb_cancel<L, C>(
    transport: &KbTransport,
    scope: &Scope,
    target: &KbCancelReconcileTarget,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
where
    L: CancelLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    validate_kb_read_scope(
        scope,
        transport.env,
        &transport.bound_account,
        transport.allow_overseas,
        false,
    )?;
    let cancel_key = &target.cancel_intent_key;
    cancel_key
        .validate()
        .map_err(|_| ConnectorError::invalid_config("kb_cancel_reconcile_invalid_cancel_key"))?;
    let symbol = normalize_kb_symbol(scope.market, &target.symbol)
        .ok_or_else(|| ConnectorError::unsupported("kb_invalid_symbol"))?;
    if cancel_key.account_id != scope.account_ref
        || normalize_kb_symbol(scope.market, &cancel_key.instrument_id).as_ref() != Some(&symbol)
    {
        return Ok(unknown("kb_cancel_reconcile_scope_mismatch"));
    }
    let link = match ledger.load_cancel_link(cancel_key).await {
        Ok(Some(link)) => link,
        Ok(None) => return Ok(unknown("kb_cancel_reconcile_link_not_found")),
        Err(err) => {
            return Ok(unknown(format!(
                "kb_cancel_reconcile_ledger_load_failed:{}",
                err.reason
            )))
        }
    };
    if link.parent_key != target.original_intent_key
        || link.attribution_mode != CancelAttributionMode::Cumulative
    {
        return Ok(unknown("kb_cancel_reconcile_link_mismatch"));
    }
    match link.link_state {
        CancelLinkState::Sent => {}
        CancelLinkState::Consumed | CancelLinkState::SupersededParentClosed => {
            return Ok(load_terminal_parent(ledger, scope, target, &symbol).await);
        }
        CancelLinkState::Sending | CancelLinkState::VoidNotSent => {
            return Ok(unknown("kb_cancel_reconcile_invalid_cancel_state"));
        }
    }
    let parent = KbReconcileTarget {
        intent_key: link.parent_key,
        order_id: target.original_order_id.clone(),
        symbol,
    };
    let snapshot =
        match reconcile_kb_order(transport, scope, &parent, ledger, clock, deadline).await? {
            Observed::Known(snapshot) => snapshot,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
    Ok(attribute_parent_cancel(ledger, cancel_key, snapshot).await)
}

async fn attribute_parent_cancel<L: CancelLedgerPort + ?Sized>(
    ledger: &L,
    cancel_key: &crate::IntentKey,
    snapshot: ReconcileSnapshot,
) -> Observed<ReconcileSnapshot> {
    let consumed = match ledger.consume_cancel(cancel_key, None).await {
        Ok(link) => link,
        Err(err) => return unknown(format!("kb_cancel_reconcile_consume_failed:{}", err.reason)),
    };
    if consumed.link_state == CancelLinkState::Consumed {
        return Observed::Known(snapshot);
    }
    if consumed.link_state == CancelLinkState::Sent
        && snapshot.status == ReconcileStatus::Closed
        && parse_nonneg_qty_u64(
            &snapshot.open_remaining,
            "kb_cancel_reconcile_invalid_remaining",
        ) == Ok(0)
    {
        return match ledger.close_cancel_parent_closed(cancel_key).await {
            Ok(_) => Observed::Known(snapshot),
            Err(err) => unknown(format!("kb_cancel_reconcile_close_failed:{}", err.reason)),
        };
    }
    unknown("kb_cancel_reconcile_insufficient_new_cancel_evidence")
}

async fn load_terminal_parent<L: CancelLedgerPort + ?Sized>(
    ledger: &L,
    scope: &Scope,
    target: &KbCancelReconcileTarget,
    symbol: &str,
) -> Observed<ReconcileSnapshot> {
    let record = match ledger.load_record(&target.original_intent_key).await {
        Ok(Some(record)) => record,
        Ok(None) => return unknown("kb_cancel_reconcile_parent_not_found"),
        Err(err) => {
            return unknown(format!(
                "kb_cancel_reconcile_ledger_load_failed:{}",
                err.reason
            ))
        }
    };
    match record.reconciled {
        Some(snapshot)
            if snapshot.vendor_id == target.original_order_id
                && normalize_kb_symbol(scope.market, &record.intent_key.instrument_id)
                    .as_deref()
                    == Some(symbol) =>
        {
            Observed::Known(snapshot)
        }
        _ => unknown("kb_cancel_reconcile_parent_snapshot_mismatch"),
    }
}

fn unknown(reason: impl Into<String>) -> Observed<ReconcileSnapshot> {
    Observed::Unknown {
        reason: reason.into(),
    }
}
