//! NH cancellation attribution from the parent order's cumulative broker evidence.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::nh::{
        env::validate_nh_read_scope,
        http::NhTransport,
        mock_origin::validate_nh_reconcile_origins,
        order::NhCancelOrderRequest,
        order_fingerprint::nh_cancel_fingerprint,
        order_ledger::{
            is_nh_cancel_record, NH_CANCEL_CLIENT_ORDER_PREFIX, NH_CANCEL_VENDOR_ID_PREFIX,
        },
        read_parse::{currency_for_market, normalize_input_symbol},
        reconcile::{
            reconcile_order, validate_target_inputs, verify_target_scope_match,
            ValidatedReconcileTarget,
        },
        types::NhCancelReconcileTarget,
    },
    core::{ConnectorError, Scope},
    order::{LedgerRecord, LedgerState},
    reconcile::{ReconcileSnapshot, ReconcileStatus},
    CancelAttributionMode, CancelLedgerPort, CancelLinkRecord, CancelLinkState, IntentKey,
};

/// Saves the verified parent observation and attributes its cumulative cancellation quantity.
/// A known result returns the parent snapshot once the cancel link is terminal.
pub(crate) async fn reconcile_unknown_cancel<L, C>(
    transport: &NhTransport,
    scope: &Scope,
    target: &NhCancelReconcileTarget,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
where
    L: CancelLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let validated = match validate_cancel_entry(transport, scope, target)? {
        Ok(validated) => validated,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let cancel_record = match ledger.load_record(&target.cancel_intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return Ok(Observed::Unknown {
                reason: "nh_cancel_reconcile_intent_not_in_ledger".to_owned(),
            });
        }
        Err(err) => {
            return Ok(Observed::Unknown {
                reason: format!("nh_reconcile_ledger_load_failed:{}", err.reason),
            });
        }
    };
    if let Err(reason) = verify_cancel_binding(scope, target, &validated, &cancel_record) {
        return Ok(Observed::Unknown { reason });
    }
    let cancel_key = &target.cancel_intent_key;
    let link = match ledger.load_cancel_link(cancel_key).await {
        Ok(Some(link)) => link,
        Ok(None) => {
            return Ok(Observed::Unknown {
                reason: "nh_cancel_reconcile_link_not_found".to_owned(),
            });
        }
        Err(err) => {
            return Ok(Observed::Unknown {
                reason: format!("nh_cancel_reconcile_link_load_failed:{}", err.reason),
            });
        }
    };
    if link.parent_key != target.original.intent_key
        || link.attribution_mode != CancelAttributionMode::Cumulative
        || link.requested_cancel_qty != cancel_record.requested_qty
    {
        return Ok(Observed::Unknown {
            reason: "nh_cancel_reconcile_link_mismatch".to_owned(),
        });
    }
    if matches!(
        link.link_state,
        CancelLinkState::Sending | CancelLinkState::VoidNotSent
    ) {
        return Ok(Observed::Unknown {
            reason: "nh_cancel_reconcile_non_reconcilable_state".to_owned(),
        });
    }
    let parent_snapshot =
        match reconcile_order(transport, scope, &target.original, ledger, clock, deadline).await? {
            Observed::Known(snap) => snap,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
    if link.link_state == CancelLinkState::Sent {
        if let Err(reason) = attribute_cancel(ledger, cancel_key, &parent_snapshot).await {
            return Ok(Observed::Unknown { reason });
        }
    }
    Ok(Observed::Known(parent_snapshot))
}

/// Entry checks in their original order. Outer `Err` is a hard error; inner `Err` is an `Unknown` reason.
fn validate_cancel_entry(
    transport: &NhTransport,
    scope: &Scope,
    target: &NhCancelReconcileTarget,
) -> Result<Result<ValidatedReconcileTarget, String>, ConnectorError> {
    validate_nh_reconcile_origins(
        transport.env,
        transport.brand,
        &transport.origin,
        &transport.auth_origin,
        transport.allow_official_mock_server,
    )?;
    validate_nh_read_scope(scope, transport.allow_overseas)?;
    if let Err(reason) = transport.check_account_ref(scope) {
        return Ok(Err(reason));
    }
    target
        .cancel_intent_key
        .validate()
        .map_err(|_| ConnectorError::invalid_config("invalid_nh_cancel_reconcile_intent_key"))?;
    let validated = validate_target_inputs(scope, &target.original)?;
    if validated.id_match.exact_order_id().is_none() {
        return Err(ConnectorError::invalid_config(
            "nh_invalid_reconcile_order_id",
        ));
    }
    if target.cancel_intent_key == target.original.intent_key {
        return Ok(Err("nh_cancel_reconcile_same_intent_key".to_owned()));
    }
    if let Err(reason) = verify_cancel_target_identity(scope, target, &validated.norm_symbol) {
        return Ok(Err(reason));
    }
    Ok(Ok(validated))
}

async fn attribute_cancel<L: CancelLedgerPort + ?Sized>(
    ledger: &L,
    cancel_key: &IntentKey,
    parent: &ReconcileSnapshot,
) -> Result<(), String> {
    let result = match ledger.consume_cancel(cancel_key, None).await {
        Ok(link) if link.link_state == CancelLinkState::Sent => {
            if parent.status != ReconcileStatus::Closed || parent.open_remaining.value() != "0" {
                return Err("nh_cancel_reconcile_attribution_pending".to_owned());
            }
            ledger.close_cancel_parent_closed(cancel_key).await
        }
        result => result,
    };
    match result {
        Ok(link) if has_terminal_attribution(&link) => Ok(()),
        Ok(_) => Err("nh_cancel_reconcile_attribution_pending".to_owned()),
        Err(err) => {
            // Another reconciliation can finalize the link between the two ledger operations.
            let finalized = ledger
                .load_cancel_link(cancel_key)
                .await
                .ok()
                .flatten()
                .as_ref()
                .is_some_and(has_terminal_attribution);
            if finalized {
                return Ok(());
            }
            Err(format!(
                "nh_cancel_reconcile_attribution_failed:{}",
                err.reason
            ))
        }
    }
}

fn has_terminal_attribution(link: &CancelLinkRecord) -> bool {
    matches!(
        link.link_state,
        CancelLinkState::Consumed | CancelLinkState::SupersededParentClosed
    )
}

fn verify_cancel_target_identity(
    scope: &Scope,
    target: &NhCancelReconcileTarget,
    norm_symbol: &str,
) -> Result<(), String> {
    verify_target_scope_match(scope, &target.original, norm_symbol)?;
    if target.cancel_intent_key.account_id != scope.account_ref {
        return Err("nh_reconcile_account_mismatch".to_owned());
    }
    let Some(cxl_sym) =
        normalize_input_symbol(scope.market, &target.cancel_intent_key.instrument_id)
    else {
        return Err("nh_reconcile_invalid_intent_symbol".to_owned());
    };
    if cxl_sym != norm_symbol {
        return Err("nh_reconcile_symbol_mismatch".to_owned());
    }
    Ok(())
}

fn verify_cancel_binding(
    scope: &Scope,
    target: &NhCancelReconcileTarget,
    validated: &ValidatedReconcileTarget,
    cancel_record: &LedgerRecord,
) -> Result<(), String> {
    if !is_nh_cancel_record(cancel_record) {
        return Err("nh_cancel_reconcile_not_cancel_record".to_owned());
    }
    match &cancel_record.state {
        LedgerState::Unknown { .. } => {}
        LedgerState::Accepted { vendor_id, .. } => {
            if !cancel_record
                .client_order_id
                .starts_with(NH_CANCEL_CLIENT_ORDER_PREFIX)
                || !vendor_id.starts_with(NH_CANCEL_VENDOR_ID_PREFIX)
            {
                return Err("nh_cancel_reconcile_not_cancel_record".to_owned());
            }
        }
        LedgerState::Sending | LedgerState::NotSent { .. } | LedgerState::Rejected { .. } => {
            return Err("nh_cancel_reconcile_non_reconcilable_state".to_owned());
        }
    }
    if cancel_record.order_currency != currency_for_market(scope.market)? {
        return Err("nh_reconcile_currency_mismatch".to_owned());
    }
    let Some(exact_order_id) = validated.id_match.exact_order_id() else {
        return Err("nh_invalid_reconcile_order_id".to_owned());
    };
    let expected_req = NhCancelOrderRequest {
        order_id: exact_order_id.to_owned(),
        symbol: validated.norm_symbol.clone(),
        quantity: cancel_record.requested_qty.clone(),
        original_intent_key: target.original.intent_key.clone(),
    };
    let expected_fp = nh_cancel_fingerprint(scope, &target.cancel_intent_key, &expected_req)
        .map_err(|_| "nh_cancel_reconcile_fingerprint_failed".to_owned())?;
    if cancel_record.fingerprint != expected_fp {
        return Err("nh_cancel_reconcile_fingerprint_mismatch".to_owned());
    }
    Ok(())
}
