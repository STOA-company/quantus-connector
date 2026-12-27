//! Read-only KB order reconciliation preserving verbatim leading-zero `vendor_id` and exact conservation.
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed, Qty,
};
use rust_decimal::Decimal;

use crate::{
    adapters::kb::{
        env::{is_valid_kb_order_no, normalize_kb_symbol, validate_kb_read_scope},
        http::KbTransport,
        order_ledger::{is_kb_cancel_record, KB_CANCEL_VENDOR_ID_PREFIX},
        parse::{currency_for_kb_market, parse_positive_whole_qty, u64_to_qty},
        read_orders::fetch_kb_orders_detailed,
        read_orders_cancel::KbConfirmedCancel,
        reconcile_cancel_eval::build_order_cancel_events,
        types::{KbOrderLifecycleStatus, KbOrderRow, KbReconcileTarget},
    },
    core::{parse_strict_decimal, ConnectorError, Scope},
    order::{LedgerRecord, LedgerState, OrderLedgerPort},
    reconcile::{ReconcileSnapshot, ReconcileStatus},
};

/// Reconciles one KB KR (`SSQM2341`) or US (`SPQM2204`) order against [`OrderLedgerPort`].
///
/// Enforces exact verbatim `vendor_id` matching (preserving leading zeros like `"0008901"`),
/// blocks cancel intents and `vendor_id == None` (`Unknown`) intents from mis-matching unrelated
/// orders, verifies `accepted == filled + cancelled + remaining`, and enforces monotonicity.
pub(crate) async fn reconcile_kb_order<L, C>(
    transport: &KbTransport,
    scope: &Scope,
    target: &KbReconcileTarget,
    ledger: &L,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
where
    L: OrderLedgerPort + ?Sized,
    C: Clock + ?Sized,
{
    let norm_symbol = validate_reconcile_inputs(transport, scope, target)?;
    if target.intent_key.account_id != scope.account_ref {
        return Ok(Observed::Unknown {
            reason: "kb_reconcile_account_mismatch".to_owned(),
        });
    }
    let Some(intent_sym) = normalize_kb_symbol(scope.market, &target.intent_key.instrument_id)
    else {
        return Ok(Observed::Unknown {
            reason: "kb_reconcile_invalid_intent_symbol".to_owned(),
        });
    };
    if intent_sym != norm_symbol {
        return Ok(Observed::Unknown {
            reason: "kb_reconcile_symbol_mismatch".to_owned(),
        });
    }
    let record = match ledger.load_record(&target.intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => {
            return Ok(Observed::Unknown {
                reason: "kb_reconcile_intent_not_in_ledger".to_owned(),
            });
        }
        Err(err) => {
            return Ok(Observed::Unknown {
                reason: format!("kb_reconcile_ledger_load_failed:{}", err.reason),
            });
        }
    };
    if let Err(reason) = verify_ledger_identity(&record, scope, &target.order_id, &norm_symbol) {
        return Ok(Observed::Unknown { reason });
    }
    let detailed =
        match fetch_kb_orders_detailed(transport, scope, Some(&norm_symbol), clock, deadline)
            .await?
        {
            Observed::Known(res) => res,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
    let Some(row) = detailed
        .snapshot
        .orders
        .iter()
        .find(|item| item.order_id == target.order_id)
    else {
        return Ok(Observed::Unknown {
            reason: "kb_reconcile_order_not_found".to_owned(),
        });
    };
    let confirmed_cancels = detailed
        .confirmed_cancels
        .get(&row.order_id)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let snapshot = match build_kb_reconcile_snapshot(
        &scope.account_ref,
        &record,
        row,
        confirmed_cancels,
        detailed.snapshot.pages_fetched,
        detailed.snapshot.observed_at,
    ) {
        Ok(snap) => snap,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    if let Err(err) = ledger.save_reconcile(&target.intent_key, &snapshot).await {
        return Ok(Observed::Unknown {
            reason: format!("kb_reconcile_ledger_save_failed:{}", err.reason),
        });
    }
    Ok(Observed::Known(snapshot))
}

fn validate_reconcile_inputs(
    transport: &KbTransport,
    scope: &Scope,
    target: &KbReconcileTarget,
) -> Result<String, ConnectorError> {
    validate_kb_read_scope(
        scope,
        transport.env,
        &transport.bound_account,
        transport.allow_overseas,
        false,
    )?;
    target
        .intent_key
        .validate()
        .map_err(|_| ConnectorError::invalid_config("kb_reconcile_invalid_intent_key"))?;
    if !is_valid_kb_order_no(&target.order_id) {
        return Err(ConnectorError::invalid_config("kb_invalid_order_no"));
    }
    normalize_kb_symbol(scope.market, &target.symbol)
        .ok_or_else(|| ConnectorError::unsupported("kb_invalid_symbol"))
}

fn verify_ledger_identity(
    record: &LedgerRecord,
    scope: &Scope,
    target_order_id: &str,
    norm_symbol: &str,
) -> Result<(), String> {
    if is_kb_cancel_record(record) {
        return Err("kb_reconcile_cancel_intent_forbidden".to_owned());
    }
    if record.intent_key.account_id != scope.account_ref {
        return Err("kb_reconcile_account_mismatch".to_owned());
    }
    let Some(record_sym) = normalize_kb_symbol(scope.market, &record.intent_key.instrument_id)
    else {
        return Err("kb_reconcile_invalid_ledger_symbol".to_owned());
    };
    if record_sym != norm_symbol {
        return Err("kb_reconcile_symbol_mismatch".to_owned());
    }
    let expected_ccy = currency_for_kb_market(scope.market)?;
    if record.order_currency != expected_ccy {
        return Err("kb_reconcile_currency_mismatch".to_owned());
    }
    // KB B2C REST never echoes client_order_id: an intent without a persisted vendor_id
    // cannot prove 1:1 linkage to an arbitrary caller-supplied order_id.
    let Some(prior_vendor) = prior_kb_vendor_id(record) else {
        return Err("kb_reconcile_missing_vendor_id".to_owned());
    };
    if prior_vendor.starts_with(KB_CANCEL_VENDOR_ID_PREFIX) {
        return Err("kb_reconcile_cancel_intent_forbidden".to_owned());
    }
    if prior_vendor != target_order_id {
        return Err("kb_reconcile_vendor_id_mismatch".to_owned());
    }
    Ok(())
}

fn build_kb_reconcile_snapshot(
    account_ref: &str,
    record: &LedgerRecord,
    row: &KbOrderRow,
    confirmed_cancels: &[KbConfirmedCancel],
    pages_fetched: usize,
    observed_at: UtcInstant,
) -> Result<ReconcileSnapshot, String> {
    if matches!(
        row.status,
        KbOrderLifecycleStatus::Unknown | KbOrderLifecycleStatus::Rejected
    ) {
        return Err("kb_reconcile_order_status_unknown".to_owned());
    }
    // KR rows carry no side; the vendor order id already links the row to this intent.
    if row.side.is_some_and(|side| side != record.intent_key.side) {
        return Err("kb_reconcile_side_mismatch".to_owned());
    }
    let requested = parse_positive_whole_qty(&record.requested_qty, "kb_reconcile_invalid_req")?;
    let accepted = parse_positive_whole_qty(&row.quantity, "kb_reconcile_invalid_accepted")?;
    if accepted > requested {
        return Err("kb_reconcile_qty_exceeds_requested".to_owned());
    }
    let filled = parse_nonneg_qty_u64(&row.filled, "kb_reconcile_invalid_filled")?;
    let cancelled =
        parse_nonneg_qty_u64(&row.confirmed_cancelled, "kb_reconcile_invalid_cancelled")?;
    let remaining = parse_nonneg_qty_u64(&row.remaining, "kb_reconcile_invalid_remaining")?;
    let accounted = filled
        .checked_add(cancelled)
        .and_then(|partial| partial.checked_add(remaining));
    if accounted != Some(accepted) {
        return Err("kb_reconcile_conservation_violation".to_owned());
    }
    let status = resolve_reconcile_status(row.status, accepted, filled, cancelled, remaining)?;
    check_prior_monotonicity(
        record,
        accepted,
        filled,
        cancelled,
        remaining,
        status,
        observed_at,
    )?;
    let fills = record
        .reconciled
        .as_ref()
        .map(|s| s.fills.clone())
        .unwrap_or_default();
    let cancels = build_order_cancel_events(record, confirmed_cancels, cancelled, observed_at)?;
    Ok(ReconcileSnapshot {
        account_id: account_ref.to_owned(),
        client_order_id: record.client_order_id.clone(),
        vendor_id: row.order_id.clone(),
        accepted_qty: u64_to_qty(accepted, "kb_reconcile_accepted")?,
        cumulative_filled: u64_to_qty(filled, "kb_reconcile_filled")?,
        confirmed_cancelled: u64_to_qty(cancelled, "kb_reconcile_cancelled")?,
        open_remaining: u64_to_qty(remaining, "kb_reconcile_remaining")?,
        fills,
        cancels,
        status,
        pages_fetched,
        last_observed_at: observed_at,
    })
}

fn resolve_reconcile_status(
    lifecycle: KbOrderLifecycleStatus,
    accepted: u64,
    filled: u64,
    cancelled: u64,
    remaining: u64,
) -> Result<ReconcileStatus, String> {
    match lifecycle {
        KbOrderLifecycleStatus::Filled => {
            if remaining != 0 || cancelled != 0 || filled != accepted {
                return Err("kb_reconcile_filled_invariant_violation".to_owned());
            }
            Ok(ReconcileStatus::Closed)
        }
        KbOrderLifecycleStatus::Cancelled => {
            if remaining != 0 || cancelled == 0 {
                return Err("kb_reconcile_cancelled_invariant_violation".to_owned());
            }
            Ok(ReconcileStatus::Closed)
        }
        KbOrderLifecycleStatus::Open | KbOrderLifecycleStatus::Partial => {
            if remaining == 0 {
                return Err("kb_reconcile_open_zero_remaining".to_owned());
            }
            Ok(ReconcileStatus::Open)
        }
        KbOrderLifecycleStatus::Unknown | KbOrderLifecycleStatus::Rejected => {
            Err("kb_reconcile_order_status_unknown".to_owned())
        }
    }
}

fn check_prior_monotonicity(
    record: &LedgerRecord,
    accepted: u64,
    filled: u64,
    cancelled: u64,
    remaining: u64,
    status: ReconcileStatus,
    observed_at: UtcInstant,
) -> Result<(), String> {
    let Some(prev) = &record.reconciled else {
        return Ok(());
    };
    let prev_acc = parse_nonneg_qty_u64(&prev.accepted_qty, "kb_reconcile_corrupt_prev")?;
    let prev_filled = parse_nonneg_qty_u64(&prev.cumulative_filled, "kb_reconcile_corrupt_prev")?;
    let prev_cancelled =
        parse_nonneg_qty_u64(&prev.confirmed_cancelled, "kb_reconcile_corrupt_prev")?;
    let prev_rem = parse_nonneg_qty_u64(&prev.open_remaining, "kb_reconcile_corrupt_prev")?;
    if accepted != prev_acc
        || filled < prev_filled
        || cancelled < prev_cancelled
        || remaining > prev_rem
        || prev.last_observed_at.utc() > observed_at.utc()
        || (prev.status == ReconcileStatus::Closed && status != ReconcileStatus::Closed)
    {
        return Err("kb_reconcile_monotonicity_violation".to_owned());
    }
    Ok(())
}

pub(crate) fn parse_nonneg_qty_u64(qty: &Qty, label: &str) -> Result<u64, String> {
    let dec = parse_strict_decimal(&qty.value()).ok_or_else(|| label.to_owned())?;
    if dec < Decimal::ZERO || !dec.fract().is_zero() {
        return Err(label.to_owned());
    }
    u64::try_from(dec).map_err(|_| label.to_owned())
}

/// Returns the verbatim persisted vendor order ID (preserving leading zeros) if accepted/reconciled.
pub(crate) fn prior_kb_vendor_id(record: &LedgerRecord) -> Option<&str> {
    if let Some(snap) = &record.reconciled {
        return Some(snap.vendor_id.as_str());
    }
    match &record.state {
        LedgerState::Accepted { vendor_id, .. } => Some(vendor_id.as_str()),
        LedgerState::Sending
        | LedgerState::NotSent { .. }
        | LedgerState::Rejected { .. }
        | LedgerState::Unknown { .. } => None,
    }
}
