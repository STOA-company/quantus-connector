//! Local LS order and cancel-link identity verification before broker inquiry.
use qb_types::Observed;

use crate::{
    adapters::ls::{
        env::resolve_us_venue,
        http::LsTransport,
        order_client_id::{
            is_ls_cancel_client_order_id, parse_ls_cancel_client_binding,
            parse_ls_recorded_order_tag, LsCancelPriorBaseline, LsRecordedOrderTag,
        },
        parse::{canonical_ls_order_id, currency_for_market, normalize_input_symbol},
        reconcile_snapshot::prior_record_vendor_id,
        types::LsReconcileTarget,
    },
    core::{ConnectorError, Market, Scope},
    CancelAttributionMode, CancelLedgerPort, CancelLinkRecord, CancelLinkState, IntentKey,
    LedgerRecord, LedgerState,
};

pub(super) struct VerifiedReconcileTarget {
    pub(super) bound_account: String,
    pub(super) query_order_id: String,
    pub(super) norm_symbol: String,
    pub(super) parent: LedgerRecord,
    pub(super) cancel: Option<VerifiedCancel>,
}

pub(super) struct VerifiedCancel {
    pub(super) link: CancelLinkRecord,
    pub(super) expected_id: Option<String>,
    pub(super) prior: Option<LsCancelPriorBaseline>,
}

fn unknown<T>(reason: impl Into<String>) -> Observed<T> {
    Observed::Unknown {
        reason: reason.into(),
    }
}

async fn load_record<L: CancelLedgerPort + ?Sized>(
    ledger: &L,
    key: &IntentKey,
) -> Observed<LedgerRecord> {
    match ledger.load_record(key).await {
        Ok(Some(record)) => Observed::Known(record),
        Ok(None) => unknown("ls_reconcile_intent_not_in_ledger"),
        Err(err) => unknown(format!("ls_reconcile_ledger_load_failed:{}", err.reason)),
    }
}

pub(super) async fn verify_reconcile_target<L: CancelLedgerPort + ?Sized>(
    transport: &LsTransport,
    scope: &Scope,
    target: &LsReconcileTarget,
    ledger: &L,
) -> Result<Observed<VerifiedReconcileTarget>, ConnectorError> {
    let Some(bound) = transport.bound_account.as_deref() else {
        return Ok(unknown("ls_reconcile_bound_account_missing"));
    };
    if bound != scope.account_ref {
        return Ok(unknown("ls_reconcile_bound_account_mismatch"));
    }
    target
        .intent_key
        .validate()
        .map_err(|_| ConnectorError::invalid_config("invalid_ls_reconcile_intent_key"))?;
    let order_id = canonical_ls_order_id(&target.order_id)
        .ok_or_else(|| ConnectorError::invalid_config("ls_invalid_order_no"))?;
    let symbol = normalize_input_symbol(scope.market, &target.symbol)
        .ok_or_else(|| ConnectorError::unsupported("ls_invalid_symbol"))?;
    if target.intent_key.account_id != scope.account_ref {
        return Ok(unknown("ls_reconcile_account_mismatch"));
    }
    if normalize_input_symbol(scope.market, &target.intent_key.instrument_id).as_deref()
        != Some(symbol.as_str())
    {
        return Ok(unknown("ls_reconcile_symbol_mismatch"));
    }
    let record = match load_record(ledger, &target.intent_key).await {
        Observed::Known(record) => record,
        Observed::Unknown { reason } => return Ok(unknown(reason)),
    };
    let link = match ledger.load_cancel_link(&target.intent_key).await {
        Ok(link) => link,
        Err(err) => {
            return Ok(unknown(format!(
                "ls_reconcile_ledger_load_failed:{}",
                err.reason
            )))
        }
    };

    let (parent, parent_id, cancel) = if let Some(link) = link {
        let (parent_id, cancel) =
            match verify_cancel(transport, scope, target, &record, link, &order_id)? {
                Observed::Known(pair) => pair,
                Observed::Unknown { reason } => return Ok(unknown(reason)),
            };
        let parent = match load_record(ledger, &cancel.link.parent_key).await {
            Observed::Known(parent) => parent,
            Observed::Unknown { reason } => return Ok(unknown(reason)),
        };
        (parent, parent_id, Some(cancel))
    } else {
        if is_ls_cancel_client_order_id(&record.client_order_id) {
            return Ok(unknown("ls_reconcile_cancel_link_missing"));
        }
        (record, order_id, None)
    };

    if let Err(reason) = verify_parent(transport, scope, target, &parent, &parent_id, &symbol)? {
        return Ok(unknown(reason));
    }
    Ok(Observed::Known(VerifiedReconcileTarget {
        bound_account: bound.to_owned(),
        query_order_id: parent_id,
        norm_symbol: symbol,
        parent,
        cancel,
    }))
}

fn verify_cancel(
    transport: &LsTransport,
    scope: &Scope,
    target: &LsReconcileTarget,
    record: &LedgerRecord,
    link: CancelLinkRecord,
    order_id: &str,
) -> Result<Observed<(String, VerifiedCancel)>, ConnectorError> {
    if link.cancel_key != target.intent_key
        || link.parent_key == link.cancel_key
        || link.parent_key.account_id != scope.account_ref
        || link.attribution_mode != CancelAttributionMode::PerCancel
        || link.requested_cancel_qty != record.requested_qty
        || currency_for_market(scope.market).as_ref() != Ok(&record.order_currency)
    {
        return Ok(unknown("ls_reconcile_invalid_cancel_link"));
    }
    if matches!(
        link.link_state,
        CancelLinkState::Sending | CancelLinkState::VoidNotSent
    ) {
        return Ok(unknown("ls_reconcile_intent_not_reconcilable"));
    }
    let Some(binding) = parse_ls_cancel_client_binding(&record.client_order_id) else {
        return Ok(unknown("ls_reconcile_invalid_cancel_binding"));
    };
    if binding.market != scope.market {
        return Ok(unknown("ls_reconcile_market_mismatch"));
    }
    if scope.market == Market::Us
        && binding.us_venue != Some(resolve_us_venue(transport.us_venue, target.us_venue)?)
    {
        return Ok(unknown("ls_reconcile_venue_mismatch"));
    }
    let expected_id = match &record.state {
        LedgerState::Accepted { vendor_id, .. } => {
            let Some(id) = canonical_ls_order_id(vendor_id) else {
                return Ok(unknown("ls_reconcile_invalid_ledger_vendor_id"));
            };
            if link
                .broker_cancel_id
                .as_ref()
                .is_some_and(|claimed| claimed != &id)
            {
                return Ok(unknown("ls_reconcile_cancel_id_conflict"));
            }
            Some(id)
        }
        LedgerState::Unknown { .. } => link.broker_cancel_id.clone(),
        LedgerState::Sending | LedgerState::NotSent { .. } | LedgerState::Rejected { .. } => {
            return Ok(unknown("ls_reconcile_intent_not_reconcilable"));
        }
    };
    if order_id != binding.original_order_id && expected_id.as_deref() != Some(order_id) {
        return Ok(unknown("ls_reconcile_order_id_mismatch"));
    }
    Ok(Observed::Known((
        binding.original_order_id,
        VerifiedCancel {
            link,
            expected_id,
            prior: binding.prior_baseline,
        },
    )))
}

fn verify_parent(
    transport: &LsTransport,
    scope: &Scope,
    target: &LsReconcileTarget,
    parent: &LedgerRecord,
    parent_id: &str,
    symbol: &str,
) -> Result<Result<(), &'static str>, ConnectorError> {
    if parent.intent_key.account_id != scope.account_ref {
        return Ok(Err("ls_reconcile_account_mismatch"));
    }
    if normalize_input_symbol(scope.market, &parent.intent_key.instrument_id).as_deref()
        != Some(symbol)
    {
        return Ok(Err("ls_reconcile_symbol_mismatch"));
    }
    if is_ls_cancel_client_order_id(&parent.client_order_id) {
        return Ok(Err("ls_reconcile_cancel_intent_mixup"));
    }
    match (
        scope.market,
        parse_ls_recorded_order_tag(&parent.client_order_id),
    ) {
        (Market::Kr, Some(LsRecordedOrderTag::Us(_)))
        | (Market::Us, Some(LsRecordedOrderTag::Kr)) => {
            return Ok(Err("ls_reconcile_market_mismatch"));
        }
        (Market::Us, Some(LsRecordedOrderTag::Us(recorded))) => {
            if resolve_us_venue(transport.us_venue, target.us_venue)? != recorded {
                return Ok(Err("ls_reconcile_venue_mismatch"));
            }
        }
        _ => {}
    }
    let Some(prior_vendor) = prior_record_vendor_id(parent) else {
        return Ok(Err("ls_unknown_intent_lacks_vendor_id_linkage"));
    };
    let Some(canonical) = canonical_ls_order_id(prior_vendor) else {
        return Ok(Err("ls_reconcile_invalid_ledger_vendor_id"));
    };
    if canonical != parent_id {
        return Ok(Err("ls_reconcile_order_id_mismatch"));
    }
    Ok(Ok(()))
}
