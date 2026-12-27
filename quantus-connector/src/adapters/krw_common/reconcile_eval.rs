//! Conservation-checked reconciliation evaluator shared across Upbit, Bithumb, and Korbit.
//!
//! Enforces `accepted == cumulative_filled + confirmed_cancelled + open_remaining` in exact
//! `Decimal` arithmetic; transitions to `ReconcileStatus::Closed` strictly iff `open_remaining == 0`.
use std::collections::BTreeMap;

use qb_types::{Currency, Observed, Price, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::krw_common::{
        idempotency::{
            is_valid_exchange_order_id, parse_canonical_spot_symbol, validate_client_order_id,
        },
        order::{KrwOrderLookup, KrwOrderSnapshot, KrwReconcileTarget},
        KrwScope,
    },
    core::parse_strict_decimal,
    order::{LedgerRecord, LedgerState, OrderLedgerPort, OrderType},
    reconcile::{ReconcileSnapshot, ReconcileStatus, RecordedCancel, RecordedFill},
};

/// Loads and verifies account/symbol/client_order_id binding for a reconcile target.
pub(crate) async fn load_and_build_lookup<L: OrderLedgerPort + ?Sized>(
    ledger: &L,
    scope: &KrwScope,
    target: &KrwReconcileTarget,
) -> Result<(LedgerRecord, KrwOrderLookup), String> {
    let venue = scope.venue;
    let parsed = parse_canonical_spot_symbol(&target.symbol)?;
    validate_client_order_id(venue, &target.client_order_id).map_err(str::to_owned)?;
    if target.intent_key.account_id != scope.account_ref {
        return Err("reconcile_account_mismatch".to_owned());
    }
    if target.intent_key.instrument_id != parsed.canonical {
        return Err("reconcile_symbol_mismatch".to_owned());
    }
    let record = match ledger.load_record(&target.intent_key).await {
        Ok(Some(rec)) => rec,
        Ok(None) => return Err("reconcile_order_not_in_ledger".to_owned()),
        Err(err) => return Err(format!("reconcile_ledger_load_failed:{}", err.reason)),
    };
    if record.client_order_id != target.client_order_id {
        return Err("reconcile_ledger_client_id_mismatch".to_owned());
    }
    let ledger_vendor_id = match &record.state {
        LedgerState::Accepted { vendor_id, .. } => Some(vendor_id.as_str()),
        LedgerState::Sending
        | LedgerState::NotSent { .. }
        | LedgerState::Rejected { .. }
        | LedgerState::Unknown { .. } => None,
    };
    let lookup = match (&target.order_id, ledger_vendor_id) {
        (Some(explicit), Some(stored)) if explicit != stored => {
            return Err("reconcile_vendor_id_mismatch".to_owned());
        }
        (Some(explicit), _) => {
            if !is_valid_exchange_order_id(explicit) {
                return Err("reconcile_invalid_order_id".to_owned());
            }
            KrwOrderLookup::by_order_id(parsed.canonical, explicit.clone())
        }
        (None, Some(stored)) => KrwOrderLookup::by_order_id(parsed.canonical, stored.to_owned()),
        (None, None) => {
            KrwOrderLookup::by_client_order_id(parsed.canonical, target.client_order_id.clone())
        }
    };
    Ok((record, lookup))
}

/// Evaluates conservation equation `accepted == filled + cancelled + remaining` and builds a
/// [`ReconcileSnapshot`] (`Closed` iff `open_remaining == 0` and order is in a terminal state).
pub(crate) fn evaluate_krw_reconcile(
    account_id: &str,
    record: &LedgerRecord,
    snap: &KrwOrderSnapshot,
    terminal_cancelled_statuses: &[&str],
    terminal_filled_statuses: &[&str],
    open_statuses: &[&str],
) -> Observed<ReconcileSnapshot> {
    if snap.id.is_empty() {
        return Observed::Unknown {
            reason: "reconcile_missing_vendor_order_id".to_owned(),
        };
    }
    if let Some(echoed_cid) = snap.client_order_id.as_deref() {
        if echoed_cid != record.client_order_id {
            return Observed::Unknown {
                reason: "reconcile_echoed_client_id_mismatch".to_owned(),
            };
        }
    }
    if let Err(reason) = verify_snapshot_identity(record, snap) {
        return Observed::Unknown {
            reason: reason.to_owned(),
        };
    }
    let Some(requested) = parse_strict_decimal(&record.requested_qty.value()) else {
        return Observed::Unknown {
            reason: "reconcile_invalid_ledger_qty".to_owned(),
        };
    };
    // `None` means a KRW-budget order, whose size is money and never comparable to a coin fill.
    let Some(accepted) = snap.amount else {
        return Observed::Unknown {
            reason: "reconcile_quote_budget_unit_ambiguous".to_owned(),
        };
    };
    if accepted <= Decimal::ZERO || accepted > requested {
        return Observed::Unknown {
            reason: "reconcile_accepted_qty_exceeds_intent".to_owned(),
        };
    }
    let filled = snap.filled;
    if filled.is_sign_negative() || filled > accepted {
        return Observed::Unknown {
            reason: "reconcile_filled_qty_out_of_bounds".to_owned(),
        };
    }
    if let Err(reason) = verify_progress(record, accepted, filled) {
        return Observed::Unknown {
            reason: reason.to_owned(),
        };
    }
    let (cancelled, remaining, status) = match classify_quantities(
        &snap.status,
        accepted,
        filled,
        snap.remaining,
        terminal_cancelled_statuses,
        terminal_filled_statuses,
        open_statuses,
    ) {
        Ok(triple) => triple,
        Err(reason) => return Observed::Unknown { reason },
    };
    let sum = match filled
        .checked_add(cancelled)
        .and_then(|s| s.checked_add(remaining))
    {
        Some(total) => total,
        None => {
            return Observed::Unknown {
                reason: "reconcile_conservation_overflow".to_owned(),
            };
        }
    };
    if sum != accepted {
        return Observed::Unknown {
            reason: "reconcile_conservation_mismatch".to_owned(),
        };
    }
    assemble_reconcile_snapshot(
        account_id,
        &record.client_order_id,
        snap,
        (accepted, filled, cancelled, remaining),
        status,
    )
}

/// The venue order must be the ledger's own order: same coin, currency, side, and vendor id.
fn verify_snapshot_identity(
    record: &LedgerRecord,
    snap: &KrwOrderSnapshot,
) -> Result<(), &'static str> {
    if snap.symbol != record.intent_key.instrument_id {
        return Err("reconcile_symbol_mismatch");
    }
    if snap.symbol.split_once('/').map(|(_, quote)| quote) != Some(record.order_currency.as_str()) {
        return Err("reconcile_currency_mismatch");
    }
    if snap.side.is_some_and(|side| side != record.intent_key.side) {
        return Err("reconcile_side_mismatch");
    }
    if snap.order_type == Some(OrderType::Market) || snap.amount_quote.is_some() {
        return Err("reconcile_quote_budget_unit_ambiguous");
    }
    let stored = record
        .reconciled
        .as_ref()
        .map(|prev| prev.vendor_id.as_str())
        .or(match &record.state {
            LedgerState::Accepted { vendor_id, .. } => Some(vendor_id.as_str()),
            LedgerState::Sending
            | LedgerState::NotSent { .. }
            | LedgerState::Rejected { .. }
            | LedgerState::Unknown { .. } => None,
        });
    if stored.is_some_and(|id| id != snap.id) {
        return Err("reconcile_vendor_id_mismatch");
    }
    Ok(())
}

/// A later read may not shrink fills or change the accepted quantity already recorded.
fn verify_progress(
    record: &LedgerRecord,
    accepted: Decimal,
    filled: Decimal,
) -> Result<(), &'static str> {
    let Some(prev) = &record.reconciled else {
        return Ok(());
    };
    if parse_strict_decimal(&prev.accepted_qty.value()) != Some(accepted) {
        return Err("reconcile_accepted_qty_changed");
    }
    if parse_strict_decimal(&prev.cumulative_filled.value()).is_none_or(|old| filled < old) {
        return Err("reconcile_non_monotonic_fill");
    }
    Ok(())
}

fn assemble_reconcile_snapshot(
    account_id: &str,
    client_order_id: &str,
    snap: &KrwOrderSnapshot,
    qtys: (Decimal, Decimal, Decimal, Decimal),
    status: ReconcileStatus,
) -> Observed<ReconcileSnapshot> {
    let (accepted, filled, cancelled, remaining) = qtys;
    let quote_code = snap.symbol.split_once('/').map_or("KRW", |(_, q)| q);
    let Ok(quote_ccy) = Currency::new(quote_code.to_owned()) else {
        return Observed::Unknown {
            reason: "reconcile_invalid_quote_currency".to_owned(),
        };
    };
    let fills = match build_fills(snap, &quote_ccy, filled) {
        Ok(map) => map,
        Err(reason) => return Observed::Unknown { reason },
    };
    let mut cancels = BTreeMap::new();
    if cancelled > Decimal::ZERO {
        let Ok(cancel_qty) = Qty::parse(&cancelled.normalize().to_string()) else {
            return Observed::Unknown {
                reason: "reconcile_invalid_cancel_qty".to_owned(),
            };
        };
        let cancel_id = format!("cancel:{}", snap.id);
        cancels.insert(
            cancel_id.clone(),
            RecordedCancel {
                cancel_id,
                qty: cancel_qty,
                sequence: 1,
                occurred_at_unix_secs: snap.timestamp_ms / 1_000,
            },
        );
    }
    let (Ok(accepted_qty), Ok(cumulative_filled), Ok(confirmed_cancelled), Ok(open_remaining)) = (
        Qty::parse(&accepted.normalize().to_string()),
        Qty::parse(&filled.normalize().to_string()),
        Qty::parse(&cancelled.normalize().to_string()),
        Qty::parse(&remaining.normalize().to_string()),
    ) else {
        return Observed::Unknown {
            reason: "reconcile_qty_format_failed".to_owned(),
        };
    };
    Observed::Known(ReconcileSnapshot {
        account_id: account_id.to_owned(),
        client_order_id: client_order_id.to_owned(),
        vendor_id: snap.id.clone(),
        accepted_qty,
        cumulative_filled,
        confirmed_cancelled,
        open_remaining,
        fills,
        cancels,
        status,
        pages_fetched: 1,
        last_observed_at: snap.observed_at,
    })
}

fn classify_quantities(
    raw_status: &str,
    accepted: Decimal,
    filled: Decimal,
    reported_remaining: Option<Decimal>,
    terminal_cancelled_statuses: &[&str],
    terminal_filled_statuses: &[&str],
    open_statuses: &[&str],
) -> Result<(Decimal, Decimal, ReconcileStatus), String> {
    if terminal_filled_statuses.contains(&raw_status) {
        if filled != accepted {
            return Err("reconcile_done_status_with_unfilled_remainder".to_owned());
        }
        return Ok((Decimal::ZERO, Decimal::ZERO, ReconcileStatus::Closed));
    }
    if terminal_cancelled_statuses.contains(&raw_status) {
        let cancelled = accepted
            .checked_sub(filled)
            .ok_or_else(|| "reconcile_cancel_underflow".to_owned())?;
        return Ok((cancelled, Decimal::ZERO, ReconcileStatus::Closed));
    }
    if open_statuses.contains(&raw_status) {
        let expected_remaining = accepted
            .checked_sub(filled)
            .ok_or_else(|| "reconcile_remaining_underflow".to_owned())?;
        if let Some(rem) = reported_remaining {
            if rem != expected_remaining {
                return Err("reconcile_open_remaining_mismatch".to_owned());
            }
        }
        let status = if expected_remaining.is_zero() {
            ReconcileStatus::Closed
        } else {
            ReconcileStatus::Open
        };
        return Ok((Decimal::ZERO, expected_remaining, status));
    }
    Err(format!("reconcile_unrecognized_status_{raw_status}"))
}

fn build_fills(
    snap: &KrwOrderSnapshot,
    quote_ccy: &Currency,
    reported_filled: Decimal,
) -> Result<BTreeMap<String, RecordedFill>, String> {
    let mut fills = BTreeMap::new();
    let mut sum = Decimal::ZERO;
    for (idx, tr) in snap.trades.iter().enumerate() {
        if tr.id.is_empty() || tr.amount <= Decimal::ZERO || tr.price <= Decimal::ZERO {
            return Err("reconcile_invalid_trade_row".to_owned());
        }
        let qty = Qty::parse(&tr.amount.normalize().to_string())
            .map_err(|_| "reconcile_invalid_fill_qty".to_owned())?;
        let price = Price::parse(&tr.price.normalize().to_string(), quote_ccy.clone())
            .map_err(|_| "reconcile_invalid_fill_price".to_owned())?;
        if let Some(existing) = fills.get(&tr.id) {
            let existing: &RecordedFill = existing;
            if existing.qty != qty || existing.price != price {
                return Err("reconcile_conflicting_duplicate_fill".to_owned());
            }
            continue;
        }
        let seq = u64::try_from(idx.saturating_add(1)).unwrap_or(u64::MAX);
        sum = sum
            .checked_add(tr.amount)
            .ok_or_else(|| "reconcile_fill_sum_overflow".to_owned())?;
        fills.insert(
            tr.id.clone(),
            RecordedFill {
                execution_id: tr.id.clone(),
                qty,
                price,
                sequence: seq,
                occurred_at_unix_secs: tr.timestamp_ms / 1_000,
            },
        );
    }
    if !fills.is_empty() && sum != reported_filled {
        return Err("reconcile_trades_sum_mismatch".to_owned());
    }
    Ok(fills)
}
