//! Broker account and US order-history checks performed under a sending claim.
use std::collections::BTreeMap;

use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use serde_json::{Map, Value};

use crate::{
    adapters::ls::{
        errors::LsOrderError,
        http::LsTransport,
        order_client_id::LsCancelPriorBaseline,
        order_validate::ValidatedLsCancel,
        parse::{
            canonical_ls_order_id_val, normalize_account_no, parse_optional_parent_order_id,
            parse_us_rejection_fields, parse_whole_u64, required_str,
        },
        read::fetch_verify_account,
        read_orders::{collect_us_order_rows, fetch_raw_us_order_pages},
        read_parse_orders_us::{index_us_order_rows, us_cancel_child_qty},
        reconcile_eval::{canonicalize_history_ids, us_row_side_matches},
    },
    core::{Market, Scope},
};

pub(crate) async fn verify_broker_account_before_write<C: Clock + ?Sized>(
    transport: &LsTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<(), LsOrderError> {
    match fetch_verify_account(transport, scope, clock, deadline).await? {
        Observed::Known(_) => Ok(()),
        Observed::Unknown { reason } => Err(LsOrderError::pre_send_rejected(reason)),
    }
}

pub(crate) async fn preflight_cancel<C: Clock + ?Sized>(
    transport: &LsTransport,
    scope: &Scope,
    validated: &ValidatedLsCancel,
    baseline: &LsCancelPriorBaseline,
    clock: &C,
    deadline: Deadline,
) -> Result<(), LsOrderError> {
    if scope.market == Market::Us {
        preflight_us_cancel_venue(transport, validated, baseline, clock, deadline).await?;
    }
    if transport.verify_account_before_write {
        verify_broker_account_before_write(transport, scope, clock, deadline).await?;
    }
    Ok(())
}

async fn preflight_us_cancel_venue<C: Clock + ?Sized>(
    transport: &LsTransport,
    validated: &ValidatedLsCancel,
    baseline: &LsCancelPriorBaseline,
    clock: &C,
    deadline: Deadline,
) -> Result<(), LsOrderError> {
    let venue = validated
        .us_venue
        .ok_or_else(|| LsOrderError::pre_send_rejected("ls_us_venue_required"))?;
    let ord_dt = validated
        .ord_dt
        .as_deref()
        .ok_or_else(|| LsOrderError::pre_send_rejected("ls_us_explicit_ord_dt_required"))?;
    let bound = transport
        .bound_account
        .as_deref()
        .ok_or_else(|| LsOrderError::pre_send_rejected("ls_bound_account_missing"))?;
    let (pages, _, _) =
        match fetch_raw_us_order_pages(transport, venue, ord_dt, None, clock, deadline).await {
            Observed::Known(tuple) => tuple,
            Observed::Unknown { reason } => return Err(LsOrderError::pre_send_rejected(reason)),
        };
    let rows = collect_us_order_rows(&pages).map_err(LsOrderError::pre_send_rejected)?;
    let normalized = canonicalize_history_ids(&rows, "OrdNo", "OrgOrdNo")
        .map_err(LsOrderError::pre_send_rejected)?;
    let rows: Vec<_> = normalized.iter().collect();
    let orig_row = find_us_original_row(&rows, bound, &validated.canonical_order_id)?;
    verify_us_original_row(orig_row, venue.as_mkt_code(), validated)?;
    let (children, _) =
        index_us_order_rows(&rows, venue, Some(bound)).map_err(LsOrderError::pre_send_rejected)?;
    let direct = children.get(&validated.canonical_order_id);
    verify_us_preflight_baseline(direct.map(Vec::as_slice).unwrap_or_default(), baseline)
}

// The durable baseline in the sending claim must include every preexisting confirmed child.
fn verify_us_preflight_baseline(
    rows: &[&Map<String, Value>],
    baseline: &LsCancelPriorBaseline,
) -> Result<(), LsOrderError> {
    let mut seen = BTreeMap::new();
    for &row in rows {
        let qty = us_cancel_child_qty(row).ok_or_else(|| {
            LsOrderError::pre_send_rejected("ls_us_cancel_unconfirmed_prior_child")
        })?;
        let id = canonical_ls_order_id_val(row.get("OrdNo")).ok_or_else(|| {
            LsOrderError::pre_send_rejected("ls_us_cancel_invalid_history_ord_no")
        })?;
        if let Some((_, previous)) = seen.insert(id, (qty, row)) {
            if previous != row {
                return Err(LsOrderError::pre_send_rejected(
                    "ls_us_cancel_conflicting_duplicate_cancel",
                ));
            }
        }
    }
    let total = seen
        .values()
        .try_fold(0_u64, |sum, (qty, _)| sum.checked_add(*qty));
    if total != Some(baseline.confirmed_cancelled) || !seen.keys().eq(baseline.cancel_ids.iter()) {
        return Err(LsOrderError::pre_send_rejected(
            "ls_us_cancel_baseline_changed",
        ));
    }
    Ok(())
}

fn find_us_original_row<'a>(
    rows: &[&'a Map<String, Value>],
    bound: &str,
    target_canonical: &str,
) -> Result<&'a Map<String, Value>, LsOrderError> {
    let mut matched: Option<&Map<String, Value>> = None;
    for &row in rows {
        if let Some(acnt) = row
            .get("AcntNo")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            if normalize_account_no(acnt) != normalize_account_no(bound) {
                return Err(LsOrderError::pre_send_rejected(
                    "ls_us_cancel_row_account_mismatch",
                ));
            }
        }
        let ord_id = canonical_ls_order_id_val(row.get("OrdNo")).ok_or_else(|| {
            LsOrderError::pre_send_rejected("ls_us_cancel_invalid_history_ord_no")
        })?;
        let parent = parse_optional_parent_order_id(row.get("OrgOrdNo"))
            .map_err(LsOrderError::pre_send_rejected)?;
        if ord_id == target_canonical && parent.is_none() {
            if let Some(prev) = matched {
                if prev != row {
                    return Err(LsOrderError::pre_send_rejected(
                        "ls_us_cancel_ambiguous_original_order",
                    ));
                }
            } else {
                matched = Some(row);
            }
        }
    }
    matched.ok_or_else(|| LsOrderError::pre_send_rejected("ls_us_cancel_original_order_not_found"))
}

fn verify_us_original_row(
    orig: &Map<String, Value>,
    expected_mkt: &str,
    validated: &ValidatedLsCancel,
) -> Result<(), LsOrderError> {
    if !matches!(
        required_str(orig, "OrdPtnCode").map_err(LsOrderError::pre_send_rejected)?,
        "01" | "02"
    ) {
        return Err(LsOrderError::pre_send_rejected(
            "ls_us_cancel_invalid_original_order_type",
        ));
    }
    if !us_row_side_matches(orig, validated.original_side) {
        return Err(LsOrderError::pre_send_rejected(
            "ls_us_cancel_side_mismatch",
        ));
    }
    if required_str(orig, "OrdMktCode").map_err(LsOrderError::pre_send_rejected)? != expected_mkt {
        return Err(LsOrderError::pre_send_rejected(
            "ls_us_cancel_venue_mismatch",
        ));
    }
    if required_str(orig, "ShtnIsuNo").map_err(LsOrderError::pre_send_rejected)?
        != validated.norm_symbol
    {
        return Err(LsOrderError::pre_send_rejected(
            "ls_us_cancel_symbol_mismatch",
        ));
    }
    if required_str(orig, "CrcyCode").map_err(LsOrderError::pre_send_rejected)? != "USD" {
        return Err(LsOrderError::pre_send_rejected(
            "ls_us_cancel_currency_mismatch",
        ));
    }
    let (rejected, rejected_qty) =
        parse_us_rejection_fields(orig).map_err(LsOrderError::pre_send_rejected)?;
    if rejected || rejected_qty.is_some_and(|qty| qty > 0) {
        return Err(LsOrderError::pre_send_rejected(
            "ls_us_cancel_parent_rejected",
        ));
    }
    let unerc = parse_whole_u64(orig.get("UnercQty"), "UnercQty")
        .map_err(LsOrderError::pre_send_rejected)?;
    if unerc == 0 || validated.qty_u64 > unerc {
        return Err(LsOrderError::pre_send_rejected(
            "ls_us_cancel_qty_exceeds_open",
        ));
    }
    Ok(())
}
