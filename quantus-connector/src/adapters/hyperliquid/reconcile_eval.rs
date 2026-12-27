//! Pure Hyperliquid reconciliation verification: identity & limit-price matching, full economic
//! execution digest retention across polls, strict terminal conservation, and monotonicity checks.
use std::collections::BTreeMap;

use qb_types::{Observed, Qty};
use rust_decimal::Decimal;

use crate::{
    adapters::hyperliquid::{
        env::{hl_normalize_cloid, hl_normalize_coin},
        read_types::{HlOrderStatusSnapshot, HlOrderStatusState, HlUserFill},
        reconcile_fills::merge_order_fills,
    },
    core::parse_strict_decimal,
    order::{LedgerRecord, LedgerState},
    reconcile::{ReconcileSnapshot, ReconcileStatus, RecordedCancel},
};

pub(crate) use crate::adapters::hyperliquid::reconcile_fills::fill_economic_exec_id;

pub(crate) struct VerifiedOrderIdentity {
    pub(crate) oid: u64,
    pub(crate) expected_cloid: String,
    pub(crate) expected_coin: String,
    pub(crate) expected_limit_px: Decimal,
    pub(crate) accepted_dec: Decimal,
}

/// Verifies that the exchange order snapshot strictly matches the persisted ledger intent on
/// coin, side, limit price, original size, client order ID, and known vendor ID.
pub(crate) fn verify_order_identity(
    record: &LedgerRecord,
    target_coin: &str,
    expected_limit_px: Decimal,
    target_oid: Option<u64>,
    target_cloid: Option<&str>,
    order: &HlOrderStatusSnapshot,
) -> Result<VerifiedOrderIdentity, &'static str> {
    if order.state == HlOrderStatusState::UnknownOid {
        return Err("hl_reconcile_unknown_oid");
    }
    let expected_cloid = hl_normalize_cloid(&record.client_order_id)
        .map_err(|_| "hl_reconcile_invalid_record_cloid")?;
    if let Some(raw_cloid) = target_cloid {
        let norm =
            hl_normalize_cloid(raw_cloid).map_err(|_| "hl_reconcile_invalid_target_cloid")?;
        if norm != expected_cloid {
            return Err("hl_reconcile_target_cloid_mismatch");
        }
    }
    let expected_coin = hl_normalize_coin(&record.intent_key.instrument_id)
        .map_err(|_| "hl_reconcile_invalid_intent_coin")?;
    let req_coin =
        hl_normalize_coin(target_coin).map_err(|_| "hl_reconcile_invalid_target_coin")?;
    if expected_coin != req_coin {
        return Err("hl_reconcile_target_coin_mismatch");
    }
    let Some(oid) = order.oid.filter(|&v| v > 0) else {
        return Err("hl_reconcile_missing_oid");
    };
    let Some(resp_coin_raw) = order.coin.as_deref() else {
        return Err("hl_reconcile_missing_order_coin");
    };
    let resp_coin =
        hl_normalize_coin(resp_coin_raw).map_err(|_| "hl_reconcile_invalid_order_coin")?;
    if resp_coin != expected_coin {
        return Err("hl_reconcile_coin_mismatch");
    }
    let Some(resp_side) = order.side else {
        return Err("hl_reconcile_missing_order_side");
    };
    if resp_side != record.intent_key.side {
        return Err("hl_reconcile_side_mismatch");
    }
    let norm_expected_px = expected_limit_px.normalize();
    if norm_expected_px <= Decimal::ZERO {
        return Err("hl_reconcile_invalid_expected_limit_px");
    }
    let Some(resp_limit_px) = order.limit_px.filter(|&p| p > Decimal::ZERO) else {
        return Err("hl_reconcile_missing_order_limit_px");
    };
    if resp_limit_px.normalize() != norm_expected_px {
        return Err("hl_reconcile_order_limit_px_mismatch");
    }
    let Some(orig_sz) = order.orig_sz.filter(|&v| v > Decimal::ZERO) else {
        return Err("hl_reconcile_missing_orig_sz");
    };
    let accepted_dec = verify_ledger_state_binding(
        record,
        target_oid,
        oid,
        orig_sz,
        order.cloid.as_deref(),
        &expected_cloid,
    )?;
    Ok(VerifiedOrderIdentity {
        oid,
        expected_cloid,
        expected_coin,
        expected_limit_px: norm_expected_px,
        accepted_dec,
    })
}

fn verify_ledger_state_binding(
    record: &LedgerRecord,
    target_oid: Option<u64>,
    resp_oid: u64,
    resp_orig_sz: Decimal,
    resp_cloid: Option<&str>,
    expected_cloid: &str,
) -> Result<Decimal, &'static str> {
    let req_dec = parse_strict_decimal(&record.requested_qty.value())
        .filter(|&v| v > Decimal::ZERO)
        .ok_or("hl_reconcile_invalid_requested_qty")?;
    match &record.state {
        LedgerState::NotSent { .. } | LedgerState::Rejected { .. } => {
            Err("hl_reconcile_terminal_non_accepted_state")
        }
        LedgerState::Accepted {
            vendor_id,
            accepted_qty,
            ..
        } => {
            let known_oid = vendor_id
                .parse::<u64>()
                .map_err(|_| "hl_reconcile_invalid_ledger_vendor_id")?;
            if let Some(t_oid) = target_oid {
                if t_oid != known_oid {
                    return Err("hl_reconcile_target_oid_mismatch");
                }
            }
            if resp_oid != known_oid {
                return Err("hl_reconcile_oid_mismatch");
            }
            if let Some(c) = resp_cloid {
                if c != expected_cloid {
                    return Err("hl_reconcile_cloid_mismatch");
                }
            }
            let acc_dec = parse_strict_decimal(&accepted_qty.value())
                .filter(|&v| v > Decimal::ZERO)
                .ok_or("hl_reconcile_invalid_accepted_qty")?;
            if resp_orig_sz != acc_dec {
                return Err("hl_reconcile_orig_sz_mismatch");
            }
            Ok(acc_dec)
        }
        LedgerState::Unknown { .. } | LedgerState::Sending => {
            if resp_cloid != Some(expected_cloid) {
                return Err("hl_reconcile_unknown_requires_verified_cloid");
            }
            if let Some(t_oid) = target_oid {
                if resp_oid != t_oid {
                    return Err("hl_reconcile_target_oid_mismatch");
                }
            }
            if let Some(prior) = &record.reconciled {
                let prior_oid = prior
                    .vendor_id
                    .parse::<u64>()
                    .map_err(|_| "hl_reconcile_invalid_prior_vendor_id")?;
                if resp_oid != prior_oid {
                    return Err("hl_reconcile_prior_oid_mismatch");
                }
            }
            if resp_orig_sz != req_dec {
                return Err("hl_reconcile_orig_sz_mismatch");
            }
            Ok(req_dec)
        }
    }
}

/// Evaluates exact Decimal conservation, merges verified prior fills with stable sequences,
/// detects duplicate-TID economic conflicts across polls, checks fill prices against side & limit,
/// and requires consistent terminal evidence before returning `Closed`.
pub(crate) fn evaluate_hl_reconcile(
    account_id: &str,
    record: &LedgerRecord,
    id: &VerifiedOrderIdentity,
    order: &HlOrderStatusSnapshot,
    fetched_fills: &[HlUserFill],
    pages_fetched: usize,
) -> Observed<ReconcileSnapshot> {
    let Ok(accepted_qty) = Qty::parse(&id.accepted_dec.normalize().to_string()) else {
        return unknown("hl_reconcile_invalid_accepted_qty");
    };
    let (fills, filled_sum) = match merge_order_fills(record, id, fetched_fills) {
        Ok(pair) => pair,
        Err(reason) => return unknown(reason),
    };
    if filled_sum > id.accepted_dec {
        return unknown("hl_reconcile_overfilled");
    }
    let (open_dec, cancel_dec, status) =
        match compute_conservation_split(order, id.accepted_dec, filled_sum) {
            Ok(split) => split,
            Err(reason) => return unknown(reason),
        };
    if let Err(reason) = verify_monotonic_against_prior(record, filled_sum, cancel_dec, open_dec) {
        return unknown(reason);
    }
    let cancels = build_cancel_map(record, id.oid, cancel_dec, order.status_timestamp_ms);
    let (Ok(cumulative_filled), Ok(confirmed_cancelled), Ok(open_remaining)) = (
        Qty::parse(&filled_sum.normalize().to_string()),
        Qty::parse(&cancel_dec.normalize().to_string()),
        Qty::parse(&open_dec.normalize().to_string()),
    ) else {
        return unknown("hl_reconcile_qty_conversion_failed");
    };
    Observed::Known(ReconcileSnapshot {
        account_id: account_id.to_owned(),
        client_order_id: id.expected_cloid.clone(),
        vendor_id: id.oid.to_string(),
        accepted_qty,
        cumulative_filled,
        confirmed_cancelled,
        open_remaining,
        fills,
        cancels,
        status,
        pages_fetched,
        last_observed_at: order.observed_at,
    })
}

fn compute_conservation_split(
    order: &HlOrderStatusSnapshot,
    accepted_dec: Decimal,
    filled_sum: Decimal,
) -> Result<(Decimal, Decimal, ReconcileStatus), &'static str> {
    match order.state {
        HlOrderStatusState::Open | HlOrderStatusState::Triggered => {
            let Some(rem) = order.remaining_sz else {
                return Err("hl_reconcile_open_missing_remaining_sz");
            };
            // Non-terminal statuses ("open"/"triggered") with zero remaining are contradictory and
            // MUST NOT be promoted to Closed or release an unknown-intent freeze.
            if rem <= Decimal::ZERO {
                return Err("hl_reconcile_open_status_zero_remaining");
            }
            let sum = filled_sum
                .checked_add(rem)
                .ok_or("hl_reconcile_conservation_overflow")?;
            if sum != accepted_dec {
                return Err("hl_reconcile_open_conservation_mismatch");
            }
            Ok((rem, Decimal::ZERO, ReconcileStatus::Open))
        }
        HlOrderStatusState::Filled => {
            if order.remaining_sz.is_some_and(|rem| !rem.is_zero()) {
                return Err("hl_reconcile_filled_nonzero_remaining");
            }
            if filled_sum != accepted_dec {
                return Err("hl_reconcile_filled_sum_mismatch");
            }
            Ok((Decimal::ZERO, Decimal::ZERO, ReconcileStatus::Closed))
        }
        HlOrderStatusState::Canceled | HlOrderStatusState::MarginCanceled => {
            if order.status_timestamp_ms.is_none() {
                return Err("hl_reconcile_canceled_missing_status_timestamp");
            }
            let Some(canceled_residual) = order.remaining_sz else {
                return Err("hl_reconcile_canceled_missing_residual_sz");
            };
            if canceled_residual <= Decimal::ZERO || canceled_residual > accepted_dec {
                return Err("hl_reconcile_canceled_invalid_residual_sz");
            }
            let sum = filled_sum
                .checked_add(canceled_residual)
                .ok_or("hl_reconcile_conservation_overflow")?;
            if sum != accepted_dec {
                return Err("hl_reconcile_missing_fills_for_canceled_order");
            }
            Ok((Decimal::ZERO, canceled_residual, ReconcileStatus::Closed))
        }
        HlOrderStatusState::Rejected => {
            if order.status_timestamp_ms.is_none() {
                return Err("hl_reconcile_rejected_missing_status_timestamp");
            }
            let Some(canceled_residual) = order.remaining_sz else {
                return Err("hl_reconcile_rejected_missing_residual_sz");
            };
            if !filled_sum.is_zero() || canceled_residual != accepted_dec {
                return Err("hl_reconcile_rejected_contradictory_fills");
            }
            Ok((Decimal::ZERO, canceled_residual, ReconcileStatus::Closed))
        }
        HlOrderStatusState::UnknownOid | HlOrderStatusState::Other => {
            Err("hl_reconcile_unhandled_state")
        }
    }
}

fn verify_monotonic_against_prior(
    record: &LedgerRecord,
    filled_sum: Decimal,
    cancel_dec: Decimal,
    open_dec: Decimal,
) -> Result<(), &'static str> {
    let Some(prior) = &record.reconciled else {
        return Ok(());
    };
    let prev_filled = parse_strict_decimal(&prior.cumulative_filled.value())
        .ok_or("hl_reconcile_prior_filled_invalid")?;
    let prev_cancel = parse_strict_decimal(&prior.confirmed_cancelled.value())
        .ok_or("hl_reconcile_prior_cancel_invalid")?;
    let prev_open = parse_strict_decimal(&prior.open_remaining.value())
        .ok_or("hl_reconcile_prior_open_invalid")?;
    if filled_sum < prev_filled || cancel_dec < prev_cancel || open_dec > prev_open {
        return Err("hl_reconcile_monotonicity_regressed");
    }
    Ok(())
}

fn build_cancel_map(
    record: &LedgerRecord,
    oid: u64,
    cancel_dec: Decimal,
    status_ts_ms: Option<u64>,
) -> BTreeMap<String, RecordedCancel> {
    let mut cancels = record
        .reconciled
        .as_ref()
        .map(|s| s.cancels.clone())
        .unwrap_or_default();
    if cancel_dec > Decimal::ZERO {
        let cancel_id = format!("hl-cancel-{oid}");
        if !cancels.contains_key(&cancel_id) {
            if let Ok(c_qty) = Qty::parse(&cancel_dec.normalize().to_string()) {
                let ts_secs = i64::try_from(status_ts_ms.unwrap_or(0) / 1_000).unwrap_or(0);
                let next_seq = cancels
                    .values()
                    .map(|c| c.sequence)
                    .max()
                    .unwrap_or(0)
                    .saturating_add(1);
                cancels.insert(
                    cancel_id.clone(),
                    RecordedCancel {
                        cancel_id,
                        qty: c_qty,
                        sequence: next_seq,
                        occurred_at_unix_secs: ts_secs,
                    },
                );
            }
        }
    }
    cancels
}

pub(crate) fn unknown<T>(reason: &str) -> Observed<T> {
    Observed::Unknown {
        reason: reason.to_owned(),
    }
}
