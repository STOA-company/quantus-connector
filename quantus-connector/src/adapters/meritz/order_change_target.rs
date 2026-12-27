//! Validates the exact active US parent before submitting a modification or cancellation.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use rust_decimal::Decimal;

use super::{
    env::{RowUsVenue, UsChangeVenuePolicy},
    http::MeritzTransport,
    parse::is_valid_yyyymmdd,
    read_orders::fetch_us_order_evals,
    types::MeritzOrderLifecycleStatus,
    write_errors::MeritzOrderError,
};
use crate::{Market, OrderSide};

pub(crate) struct UsOriginalLookup<'a> {
    pub(crate) target_order_no: u64,
    pub(crate) expected_symbol: &'a str,
    pub(crate) expected_side: OrderSide,
    pub(crate) expected_order_date: Option<&'a str>,
    pub(crate) venue_policy: UsChangeVenuePolicy,
    pub(crate) requested_qty: Decimal,
}

pub(crate) async fn resolve_us_change_target<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    market: Market,
    lookup: &UsOriginalLookup<'_>,
    clock: &C,
    deadline: Deadline,
) -> Result<Option<String>, MeritzOrderError> {
    if market != Market::Us {
        return Ok(None);
    }
    let history =
        match fetch_us_order_evals(transport, Some(lookup.expected_symbol), clock, deadline).await?
        {
            Observed::Known(history) => history,
            Observed::Unknown { reason } => {
                let reason = match reason.as_str() {
                    "meritz_us_conflicting_venue" | "meritz_us_venue_mismatch" => {
                        "meritz_change_venue_mismatch".to_owned()
                    }
                    _ => reason,
                };
                return Err(MeritzOrderError::pre_send_rejected(reason));
            }
        };
    let entry = history
        .orders
        .iter()
        .find(|e| e.order_no_u64 == lookup.target_order_no)
        .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_order_not_found"))?;
    if !matches!(
        entry.row.status,
        MeritzOrderLifecycleStatus::Open | MeritzOrderLifecycleStatus::Partial
    ) || entry
        .remaining
        .is_none_or(|remaining| lookup.requested_qty > remaining)
    {
        return Err(MeritzOrderError::pre_send_rejected("meritz_order_not_open"));
    }
    if entry.row.side != Some(lookup.expected_side) {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_change_side_mismatch",
        ));
    }
    let date = entry
        .row
        .order_date
        .as_deref()
        .filter(|d| is_valid_yyyymmdd(d))
        .ok_or_else(|| MeritzOrderError::pre_send_rejected("meritz_change_invalid_order_date"))?;
    if lookup
        .expected_order_date
        .is_some_and(|expected| expected != date)
    {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_change_order_date_mismatch",
        ));
    }
    let venue = entry
        .row
        .us_venue
        .map_or(RowUsVenue::Unspecified, RowUsVenue::Known);
    if !lookup.venue_policy.is_satisfied_by(venue) {
        return Err(MeritzOrderError::pre_send_rejected(
            "meritz_change_venue_mismatch",
        ));
    }
    Ok(Some(date.to_owned()))
}
