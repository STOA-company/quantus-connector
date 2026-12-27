//! Pure reconciliation page validation, event deduplication, and exact decimal conservation check.
use std::collections::BTreeMap;

use qb_types::{Currency, Observed, Price, Qty};
use rust_decimal::Decimal;

use crate::{
    core::{is_safe_identifier, parse_strict_decimal},
    order::{LedgerRecord, LedgerState},
    page::CollectedPages,
    reconcile::{
        ReconcileSnapshot, ReconcileStatus, ReconcileTarget, ReconcileWireEvent, ReconcileWirePage,
        RecordedCancel, RecordedFill,
    },
};

struct PageHeaderExpectation {
    vendor_id: String,
    accepted_qty: Decimal,
    open_remaining: Decimal,
}

struct EventScope<'a> {
    account_id: &'a str,
    client_order_id: &'a str,
    vendor_id: &'a str,
    order_currency: &'a Currency,
}

pub(crate) fn evaluate_pages(
    target: &ReconcileTarget,
    existing: &LedgerRecord,
    collected: &CollectedPages<ReconcileWirePage>,
) -> Observed<ReconcileSnapshot> {
    let header = match validate_page_headers(target, existing, &collected.items) {
        Ok(header) => header,
        Err(reason) => return Observed::Unknown { reason },
    };
    let mut fills = existing
        .reconciled
        .as_ref()
        .map(|snap| snap.fills.clone())
        .unwrap_or_default();
    let mut cancels = existing
        .reconciled
        .as_ref()
        .map(|snap| snap.cancels.clone())
        .unwrap_or_default();
    let scope = EventScope {
        account_id: &target.intent_key.account_id,
        client_order_id: &target.client_order_id,
        vendor_id: &header.vendor_id,
        order_currency: &existing.order_currency,
    };

    for page in &collected.items {
        for event in &page.events {
            if let Err(reason) = apply_event(&scope, event, &mut fills, &mut cancels) {
                return Observed::Unknown { reason };
            }
        }
    }

    match build_verified_snapshot(target, &header, fills, cancels, collected) {
        Ok(snapshot) => Observed::Known(snapshot),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn validate_page_headers(
    target: &ReconcileTarget,
    existing: &LedgerRecord,
    pages: &[ReconcileWirePage],
) -> Result<PageHeaderExpectation, String> {
    let Some(first) = pages.first() else {
        return Err("reconcile_empty_pages".to_owned());
    };
    let intent_qty = existing_intent_qty(existing)?;
    let prior_vendor = existing_vendor_id(target, existing);
    let prior_accepted = existing_accepted_qty(existing)?;
    let expected = parse_single_header(first, target, intent_qty, prior_vendor, prior_accepted)?;

    for page in pages.iter().skip(1) {
        let next = parse_single_header(
            page,
            target,
            intent_qty,
            Some(&expected.vendor_id),
            Some(expected.accepted_qty),
        )?;
        if next.open_remaining != expected.open_remaining {
            return Err("reconcile_open_remaining_inconsistent".to_owned());
        }
    }
    Ok(expected)
}

fn existing_intent_qty(existing: &LedgerRecord) -> Result<Decimal, String> {
    let dec = parse_strict_decimal(&existing.requested_qty.value())
        .ok_or_else(|| "reconcile_corrupt_ledger_requested_qty".to_owned())?;
    if dec <= Decimal::ZERO {
        return Err("reconcile_corrupt_ledger_requested_qty".to_owned());
    }
    Ok(dec)
}

fn existing_vendor_id<'a>(
    target: &'a ReconcileTarget,
    existing: &'a LedgerRecord,
) -> Option<&'a str> {
    if let Some(id) = target.vendor_id.as_deref() {
        return Some(id);
    }
    if let Some(snap) = &existing.reconciled {
        return Some(snap.vendor_id.as_str());
    }
    match &existing.state {
        LedgerState::Accepted { vendor_id, .. } => Some(vendor_id.as_str()),
        LedgerState::Sending
        | LedgerState::NotSent { .. }
        | LedgerState::Rejected { .. }
        | LedgerState::Unknown { .. } => None,
    }
}

fn existing_accepted_qty(existing: &LedgerRecord) -> Result<Option<Decimal>, String> {
    if let Some(snap) = &existing.reconciled {
        let dec = parse_strict_decimal(&snap.accepted_qty.value())
            .ok_or_else(|| "reconcile_corrupt_ledger_accepted_qty".to_owned())?;
        return Ok(Some(dec));
    }
    match &existing.state {
        LedgerState::Accepted { accepted_qty, .. } => {
            let dec = parse_strict_decimal(&accepted_qty.value())
                .ok_or_else(|| "reconcile_corrupt_ledger_accepted_qty".to_owned())?;
            Ok(Some(dec))
        }
        LedgerState::Sending
        | LedgerState::NotSent { .. }
        | LedgerState::Rejected { .. }
        | LedgerState::Unknown { .. } => Ok(None),
    }
}

fn parse_single_header(
    page: &ReconcileWirePage,
    target: &ReconcileTarget,
    intent_qty: Decimal,
    expected_vendor: Option<&str>,
    expected_accepted: Option<Decimal>,
) -> Result<PageHeaderExpectation, String> {
    if page.account_id != target.intent_key.account_id {
        return Err("reconcile_account_mismatch".to_owned());
    }
    if page.client_order_id != target.client_order_id {
        return Err("reconcile_client_order_id_mismatch".to_owned());
    }
    if !is_safe_identifier(&page.vendor_id) {
        return Err("reconcile_invalid_vendor_id".to_owned());
    }
    if let Some(vendor) = expected_vendor {
        if page.vendor_id != vendor {
            return Err("reconcile_vendor_id_mismatch".to_owned());
        }
    }
    let accepted_qty = parse_strict_decimal(&page.accepted_qty)
        .ok_or_else(|| "reconcile_invalid_accepted_qty".to_owned())?;
    if accepted_qty <= Decimal::ZERO {
        return Err("reconcile_non_positive_accepted_qty".to_owned());
    }
    if accepted_qty > intent_qty {
        return Err("reconcile_accepted_qty_exceeds_intent".to_owned());
    }
    if let Some(prior) = expected_accepted {
        if accepted_qty != prior {
            return Err("reconcile_accepted_qty_mismatch".to_owned());
        }
    }
    let open_remaining = parse_strict_decimal(&page.open_remaining)
        .ok_or_else(|| "reconcile_invalid_open_remaining".to_owned())?;
    if open_remaining < Decimal::ZERO {
        return Err("reconcile_negative_open_remaining".to_owned());
    }
    Ok(PageHeaderExpectation {
        vendor_id: page.vendor_id.clone(),
        accepted_qty,
        open_remaining,
    })
}

struct FillWire<'a> {
    execution_id: &'a str,
    qty: &'a str,
    price: &'a str,
    currency: &'a str,
    sequence: u64,
    occurred_at_unix_secs: i64,
}

fn apply_event(
    scope: &EventScope<'_>,
    event: &ReconcileWireEvent,
    fills: &mut BTreeMap<String, RecordedFill>,
    cancels: &mut BTreeMap<String, RecordedCancel>,
) -> Result<(), String> {
    match event {
        ReconcileWireEvent::Fill {
            execution_id,
            account_id,
            client_order_id,
            vendor_id,
            qty,
            price,
            currency,
            sequence,
            occurred_at_unix_secs,
        } => {
            verify_event_binding(scope, account_id, client_order_id, vendor_id)?;
            apply_fill_event(
                scope.order_currency,
                FillWire {
                    execution_id,
                    qty,
                    price,
                    currency,
                    sequence: *sequence,
                    occurred_at_unix_secs: *occurred_at_unix_secs,
                },
                fills,
            )
        }
        ReconcileWireEvent::Cancel {
            cancel_id,
            account_id,
            client_order_id,
            vendor_id,
            qty,
            sequence,
            occurred_at_unix_secs,
        } => {
            verify_event_binding(scope, account_id, client_order_id, vendor_id)?;
            apply_cancel_event(cancel_id, qty, *sequence, *occurred_at_unix_secs, cancels)
        }
    }
}

fn apply_fill_event(
    expected_currency: &Currency,
    wire: FillWire<'_>,
    fills: &mut BTreeMap<String, RecordedFill>,
) -> Result<(), String> {
    if !is_safe_identifier(wire.execution_id) {
        return Err("reconcile_invalid_execution_id".to_owned());
    }
    let qty_dec = parse_positive_decimal(wire.qty, "fill_qty")?;
    let price_dec = parse_positive_decimal(wire.price, "fill_price")?;
    let ccy =
        Currency::new(wire.currency).map_err(|_| "reconcile_invalid_fill_currency".to_owned())?;
    if &ccy != expected_currency {
        return Err("reconcile_fill_currency_mismatch".to_owned());
    }
    let fill = RecordedFill {
        execution_id: wire.execution_id.to_owned(),
        qty: decimal_to_qty(qty_dec, "fill_qty")?,
        price: Price::parse(&price_dec.normalize().to_string(), ccy)
            .map_err(|_| "reconcile_invalid_fill_price".to_owned())?,
        sequence: wire.sequence,
        occurred_at_unix_secs: wire.occurred_at_unix_secs,
    };
    if let Some(existing) = fills.get(wire.execution_id) {
        if existing != &fill {
            return Err("reconcile_conflicting_duplicate_execution".to_owned());
        }
    } else {
        fills.insert(wire.execution_id.to_owned(), fill);
    }
    Ok(())
}

fn apply_cancel_event(
    cancel_id: &str,
    qty: &str,
    sequence: u64,
    occurred_at_unix_secs: i64,
    cancels: &mut BTreeMap<String, RecordedCancel>,
) -> Result<(), String> {
    if !is_safe_identifier(cancel_id) {
        return Err("reconcile_invalid_cancel_id".to_owned());
    }
    let qty_dec = parse_positive_decimal(qty, "cancel_qty")?;
    let cancel = RecordedCancel {
        cancel_id: cancel_id.to_owned(),
        qty: decimal_to_qty(qty_dec, "cancel_qty")?,
        sequence,
        occurred_at_unix_secs,
    };
    if let Some(existing) = cancels.get(cancel_id) {
        if existing != &cancel {
            return Err("reconcile_conflicting_duplicate_cancel".to_owned());
        }
    } else {
        cancels.insert(cancel_id.to_owned(), cancel);
    }
    Ok(())
}

fn verify_event_binding(
    scope: &EventScope<'_>,
    ev_account: &str,
    ev_client: &str,
    ev_vendor: &str,
) -> Result<(), String> {
    if ev_account != scope.account_id {
        return Err("reconcile_event_account_mismatch".to_owned());
    }
    if ev_client != scope.client_order_id || ev_vendor != scope.vendor_id {
        return Err("reconcile_event_order_mismatch".to_owned());
    }
    Ok(())
}

fn parse_positive_decimal(text: &str, label: &str) -> Result<Decimal, String> {
    let dec = parse_strict_decimal(text).ok_or_else(|| format!("reconcile_invalid_{label}"))?;
    if dec <= Decimal::ZERO {
        return Err(format!("reconcile_non_positive_{label}"));
    }
    Ok(dec)
}

fn decimal_to_qty(value: Decimal, label: &str) -> Result<Qty, String> {
    Qty::parse(&value.normalize().to_string()).map_err(|_| format!("reconcile_invalid_{label}"))
}

fn sum_quantities<I>(items: I) -> Result<Decimal, String>
where
    I: IntoIterator<Item = String>,
{
    let mut total = Decimal::ZERO;
    for text in items {
        let dec =
            parse_strict_decimal(&text).ok_or_else(|| "reconcile_invalid_event_qty".to_owned())?;
        total = total
            .checked_add(dec)
            .ok_or_else(|| "reconcile_qty_overflow".to_owned())?;
    }
    Ok(total)
}

fn build_verified_snapshot(
    target: &ReconcileTarget,
    header: &PageHeaderExpectation,
    fills: BTreeMap<String, RecordedFill>,
    cancels: BTreeMap<String, RecordedCancel>,
    collected: &CollectedPages<ReconcileWirePage>,
) -> Result<ReconcileSnapshot, String> {
    let cumulative_filled = sum_quantities(fills.values().map(|f| f.qty.value()))?;
    let confirmed_cancelled = sum_quantities(cancels.values().map(|c| c.qty.value()))?;

    if cumulative_filled > header.accepted_qty {
        return Err("reconcile_overfill".to_owned());
    }
    if confirmed_cancelled > header.accepted_qty {
        return Err("reconcile_over_cancel".to_owned());
    }
    if header.open_remaining > header.accepted_qty {
        return Err("reconcile_remaining_exceeds_accepted".to_owned());
    }
    let accounted = cumulative_filled
        .checked_add(confirmed_cancelled)
        .and_then(|sum| sum.checked_add(header.open_remaining))
        .ok_or_else(|| "reconcile_qty_overflow".to_owned())?;
    if accounted != header.accepted_qty {
        return Err("reconcile_conservation_mismatch".to_owned());
    }

    let status = if header.open_remaining.is_zero() {
        ReconcileStatus::Closed
    } else {
        ReconcileStatus::Open
    };
    Ok(ReconcileSnapshot {
        account_id: target.intent_key.account_id.clone(),
        client_order_id: target.client_order_id.clone(),
        vendor_id: header.vendor_id.clone(),
        accepted_qty: decimal_to_qty(header.accepted_qty, "accepted_qty")?,
        cumulative_filled: decimal_to_qty(cumulative_filled, "cumulative_filled")?,
        confirmed_cancelled: decimal_to_qty(confirmed_cancelled, "confirmed_cancelled")?,
        open_remaining: decimal_to_qty(header.open_remaining, "open_remaining")?,
        fills,
        cancels,
        status,
        pages_fetched: collected.pages_fetched,
        last_observed_at: collected.last_observed_at,
    })
}
