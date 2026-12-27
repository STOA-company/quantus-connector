//! Read-only Toss order reconciliation against [`OrderLedgerPort`].
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::toss::{
        env::{market_currency_str, validate_toss_symbol},
        http::{validate_toss_read_scope, TossTransport},
        read::fetch_toss_orders_for_reconcile,
        reconcile_eval::{evaluate_toss_reconcile, prior_record_vendor_id},
        types::{TossOrderRecord, TossOrderSnapshot, TossReconcileTarget},
    },
    core::{is_safe_identifier, ConnectorError, Scope},
    order::{IntentKey, LedgerRecord, OrderLedgerPort},
    reconcile::ReconcileSnapshot,
};

pub(crate) async fn reconcile_toss_order<L, C>(
    transport: &TossTransport,
    scope: &Scope,
    target: &TossReconcileTarget,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    validate_toss_read_scope(scope, transport.env, transport.allow_us_pilot)?;
    let valid_symbol = validate_reconcile_target(scope, target)?;
    if target.intent_key.account_id != scope.account_ref {
        return Ok(Observed::Unknown {
            reason: "toss_reconcile_account_mismatch".to_owned(),
        });
    }
    if target.intent_key.instrument_id != valid_symbol {
        return Ok(Observed::Unknown {
            reason: "toss_reconcile_symbol_mismatch".to_owned(),
        });
    }
    let expected_ccy = market_currency_str(scope.market)?;
    let record = match load_verified_record(
        ledger,
        &target.intent_key,
        &scope.account_ref,
        &valid_symbol,
        expected_ccy,
    )
    .await
    {
        Ok(rec) => rec,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let expected_order_id = match resolve_expected_order_id(target, &record) {
        Ok(oid) => oid,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let rows =
        match fetch_toss_orders_for_reconcile(transport, scope, &valid_symbol, clock, deadline)
            .await?
        {
            Observed::Known(rows) => rows,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
    let snapshot = match select_matching_order(&rows, &record, expected_order_id.as_deref())
        .and_then(|matched| evaluate_toss_reconcile(&scope.account_ref, &record, matched))
    {
        Ok(snap) => snap,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    if let Err(err) = ledger.save_reconcile(&target.intent_key, &snapshot).await {
        return Ok(Observed::Unknown {
            reason: format!("toss_reconcile_ledger_save_failed:{}", err.reason),
        });
    }
    Ok(Observed::Known(snapshot))
}

fn validate_reconcile_target(
    scope: &Scope,
    target: &TossReconcileTarget,
) -> Result<String, ConnectorError> {
    target
        .intent_key
        .validate()
        .map_err(|_| ConnectorError::invalid_config("invalid_toss_reconcile_intent_key"))?;
    let valid_symbol = validate_toss_symbol(scope.market, &target.symbol)?;
    if target
        .order_id
        .as_deref()
        .is_some_and(|oid| !is_safe_identifier(oid))
    {
        return Err(ConnectorError::invalid_config("invalid_toss_order_id"));
    }
    Ok(valid_symbol)
}

async fn load_verified_record<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    intent_key: &IntentKey,
    account_ref: &str,
    symbol: &str,
    expected_ccy: &str,
) -> Result<LedgerRecord, String> {
    let record = match ledger.load_record(intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => return Err("toss_reconcile_intent_not_in_ledger".to_owned()),
        Err(err) => return Err(format!("toss_reconcile_ledger_load_failed:{}", err.reason)),
    };
    if record.intent_key.account_id != account_ref {
        return Err("toss_reconcile_account_mismatch".to_owned());
    }
    if record.intent_key.instrument_id != symbol {
        return Err("toss_reconcile_symbol_mismatch".to_owned());
    }
    if record.order_currency.as_str() != expected_ccy {
        return Err("toss_reconcile_currency_mismatch".to_owned());
    }
    Ok(record)
}

fn resolve_expected_order_id(
    target: &TossReconcileTarget,
    record: &LedgerRecord,
) -> Result<Option<String>, String> {
    let prior = prior_record_vendor_id(record);
    match (&target.order_id, prior) {
        (Some(req_id), Some(prev_id)) if req_id != prev_id => {
            Err("toss_reconcile_order_id_mismatch".to_owned())
        }
        (Some(req_id), _) => Ok(Some(req_id.clone())),
        (None, Some(prev_id)) => Ok(Some(prev_id.to_owned())),
        (None, None) => Ok(None),
    }
}

fn select_matching_order<'a>(
    rows: &'a [TossOrderRecord],
    record: &LedgerRecord,
    expected_order_id: Option<&str>,
) -> Result<&'a TossOrderSnapshot, String> {
    let matches: Vec<&TossOrderRecord> = match expected_order_id {
        Some(oid) => rows
            .iter()
            .filter(|row| row.snapshot.order_id == oid)
            .collect(),
        None => rows
            .iter()
            .filter(|row| {
                row.snapshot.client_order_id.as_deref() == Some(record.client_order_id.as_str())
            })
            .collect(),
    };
    let row = match matches.as_slice() {
        [] => return Err("toss_reconcile_order_not_found".to_owned()),
        [only] => *only,
        _ => return Err("toss_reconcile_ambiguous_order".to_owned()),
    };
    if row.snapshot.symbol != record.intent_key.instrument_id {
        return Err("toss_reconcile_symbol_mismatch".to_owned());
    }
    if row.side.is_some_and(|side| side != record.intent_key.side) {
        return Err("toss_reconcile_side_mismatch".to_owned());
    }
    if let Some(cid) = row.snapshot.client_order_id.as_deref() {
        if !record.client_order_id.is_empty() && cid != record.client_order_id {
            return Err("toss_reconcile_client_order_id_mismatch".to_owned());
        }
    }
    Ok(&row.snapshot)
}
