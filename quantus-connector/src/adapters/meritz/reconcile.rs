//! Bound-account Meritz order reconciliation from complete order history.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use super::{
    env::validate_meritz_read_scope,
    http::MeritzTransport,
    order_ledger::is_meritz_cancel_intent_record,
    parse::{normalize_input_symbol, parse_meritz_order_no_str},
    read_orders::{
        fetch_kr_order_evals, fetch_us_order_evals, EvaluatedMeritzOrder, EvaluatedMeritzOrderList,
    },
    read_origin::validate_meritz_read_origin,
    reconcile_cancel::{attribute_cancel, select_cancel_evidence, validate_cancel_link},
    reconcile_snapshot::{
        build_meritz_reconcile_snapshot, prior_record_vendor_id, MeritzSnapshotCtx,
    },
    types::MeritzReconcileTarget,
};
use crate::{
    Broker, CancelLedgerPort, CancelLinkRecord, ConnectorError, IntentKey, LedgerRecord,
    LedgerState, Market, ReconcileSnapshot, Scope,
};

impl<M> Broker<M> {
    /// Saves Meritz history against the original order and reconciles a linked cancel by broker ID.
    pub async fn meritz_reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &MeritzReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: CancelLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        reconcile_order(
            &self.require_meritz()?.transport,
            scope,
            target,
            ledger,
            clock,
            deadline,
        )
        .await
    }
}

/// Reconciles one Meritz KR or US order against order history and persists into `ledger`.
///
/// Enforces Core Invariant 2 BEFORE any HTTP history fetch or ledger write:
/// if `transport.bound_account` is `None` or differs from `scope.account_ref`,
/// immediately returns `Observed::Unknown` with **0 HTTP calls** and **0 ledger saves**.
pub(crate) async fn reconcile_order<L, C>(
    transport: &MeritzTransport,
    scope: &Scope,
    target: &MeritzReconcileTarget,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
where
    L: CancelLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    // Order reconciliation never uses the operator-approved official read host: pin
    // `approved = false` (as KB does) so a Prod/official-host handle is refused with 0 HTTP.
    validate_meritz_read_origin(transport.env, &transport.origin, false)?;
    validate_meritz_read_scope(scope, transport.allow_overseas)?;
    target
        .intent_key
        .validate()
        .map_err(|_| ConnectorError::invalid_config("invalid_meritz_reconcile_intent_key"))?;
    let (target_no, norm_symbol) =
        validate_lookup_inputs(scope.market, &target.order_id, &target.symbol)?;
    if let Err(reason) = check_bound_account_and_identity(transport, scope, target, &norm_symbol) {
        return Ok(Observed::Unknown { reason });
    }
    let record = match load_meritz_record(ledger, &target.intent_key).await {
        Ok(record) => record,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let (parent, link) = match load_parent(ledger, target, &record, target_no, scope.market).await {
        Ok(result) => result,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    if let Err(reason) = validate_parent_record(&parent, target_no) {
        return Ok(Observed::Unknown { reason });
    }
    let list =
        match fetch_market_history(transport, scope.market, &norm_symbol, clock, deadline).await? {
            Observed::Known(l) => l,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
    let evaluated = match select_exact_order(&list.orders, target_no, &norm_symbol) {
        Ok(entry) => entry,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let ctx = MeritzSnapshotCtx {
        account_ref: &scope.account_ref,
        market: scope.market,
        expected_symbol: &norm_symbol,
        record: &parent,
        pages_fetched: list.pages_fetched,
        observed_at: list.observed_at,
    };
    let snapshot = match build_meritz_reconcile_snapshot(&ctx, evaluated) {
        Observed::Known(snap) => snap,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let cancel_id = match &link {
        Some(link) => match select_cancel_evidence(link, &record, &parent, &snapshot) {
            Ok(id) => id,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        },
        None => None,
    };
    if let Err(err) = ledger.save_reconcile(&parent.intent_key, &snapshot).await {
        return Ok(Observed::Unknown {
            reason: format!("meritz_reconcile_ledger_save_failed:{}", err.reason),
        });
    }
    if let Some(link) = link {
        if let Err(reason) = attribute_cancel(ledger, link, &snapshot, cancel_id.as_deref()).await {
            return Ok(Observed::Unknown { reason });
        }
    }
    Ok(Observed::Known(snapshot))
}

async fn load_parent(
    ledger: &(impl CancelLedgerPort + ?Sized),
    target: &MeritzReconcileTarget,
    record: &LedgerRecord,
    target_no: u64,
    market: Market,
) -> Result<(LedgerRecord, Option<CancelLinkRecord>), String> {
    let link = ledger
        .load_cancel_link(&target.intent_key)
        .await
        .map_err(|err| format!("meritz_reconcile_link_load_failed:{}", err.reason))?;
    let Some(link) = link else {
        if is_meritz_cancel_intent_record(record) || target.original_intent_key.is_some() {
            return Err("meritz_reconcile_cancel_link_not_found".to_owned());
        }
        return Ok((record.clone(), None));
    };
    validate_cancel_link(target, record, &link, target_no, market)?;
    let parent = load_meritz_record(ledger, &link.parent_key).await?;
    if parent.intent_key.side != record.intent_key.side {
        return Err("meritz_reconcile_side_mismatch".to_owned());
    }
    Ok((parent, Some(link)))
}

async fn load_meritz_record(
    ledger: &(impl CancelLedgerPort + ?Sized),
    key: &IntentKey,
) -> Result<LedgerRecord, String> {
    let record = ledger
        .load_record(key)
        .await
        .map_err(|err| format!("meritz_reconcile_ledger_load_failed:{}", err.reason))?
        .ok_or_else(|| "meritz_reconcile_intent_not_in_ledger".to_owned())?;
    if record.intent_key != *key {
        return Err("meritz_reconcile_intent_key_mismatch".to_owned());
    }
    Ok(record)
}

fn validate_parent_record(record: &LedgerRecord, target_no: u64) -> Result<(), String> {
    if is_meritz_cancel_intent_record(record)
        || matches!(
            record.state,
            LedgerState::NotSent { .. } | LedgerState::Rejected { .. }
        )
    {
        return Err("meritz_reconcile_non_reconcilable_state".to_owned());
    }
    let prior_vendor = prior_record_vendor_id(record)
        .ok_or_else(|| "meritz_reconcile_unknown_order_missing_vendor_id".to_owned())?;
    let (prior_no, _) = parse_meritz_order_no_str(prior_vendor)
        .ok_or_else(|| "meritz_reconcile_invalid_prior_vendor_id".to_owned())?;
    if prior_no != target_no {
        return Err("meritz_reconcile_order_id_mismatch".to_owned());
    }
    Ok(())
}

fn check_bound_account_and_identity(
    transport: &MeritzTransport,
    scope: &Scope,
    target: &MeritzReconcileTarget,
    norm_symbol: &str,
) -> Result<(), String> {
    match transport.bound_account.as_deref() {
        None => return Err("meritz_reconcile_bound_account_unconfigured".to_owned()),
        Some(bound) if bound != scope.account_ref => {
            return Err("meritz_reconcile_bound_account_mismatch".to_owned());
        }
        Some(_) => {}
    }
    if target.intent_key.account_id != scope.account_ref {
        return Err("meritz_reconcile_account_mismatch".to_owned());
    }
    let Some(intent_sym) = normalize_input_symbol(scope.market, &target.intent_key.instrument_id)
    else {
        return Err("meritz_reconcile_invalid_intent_symbol".to_owned());
    };
    if intent_sym != norm_symbol {
        return Err("meritz_reconcile_symbol_mismatch".to_owned());
    }
    Ok(())
}

fn validate_lookup_inputs(
    market: Market,
    order_id: &str,
    symbol: &str,
) -> Result<(u64, String), ConnectorError> {
    let (num, _) = parse_meritz_order_no_str(order_id)
        .ok_or_else(|| ConnectorError::invalid_config("meritz_invalid_order_no"))?;
    let norm_symbol = normalize_input_symbol(market, symbol)
        .ok_or_else(|| ConnectorError::unsupported("meritz_invalid_symbol"))?;
    Ok((num, norm_symbol))
}

async fn fetch_market_history<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    market: Market,
    norm_symbol: &str,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<EvaluatedMeritzOrderList>, ConnectorError> {
    match market {
        Market::Kr => fetch_kr_order_evals(transport, Some(norm_symbol), clock, deadline).await,
        Market::Us => fetch_us_order_evals(transport, Some(norm_symbol), clock, deadline).await,
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

fn select_exact_order<'a>(
    orders: &'a [EvaluatedMeritzOrder],
    target_no: u64,
    norm_symbol: &str,
) -> Result<&'a EvaluatedMeritzOrder, String> {
    let matching: Vec<&EvaluatedMeritzOrder> = orders
        .iter()
        .filter(|e| e.order_no_u64 == target_no && e.row.symbol == norm_symbol)
        .collect();
    match matching.as_slice() {
        [single] => Ok(single),
        [] => Err("meritz_reconcile_order_not_found".to_owned()),
        _ => Err("meritz_reconcile_ambiguous_order".to_owned()),
    }
}
