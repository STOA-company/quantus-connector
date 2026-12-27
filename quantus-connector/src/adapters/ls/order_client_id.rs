//! Structural LS `client_order_id` and cancel `vendor_id` tagging and binding parsers.
//!
//! Encodes market, US venue (`81` NYSE / `82` NASDAQ), cancel-to-original order linkage, and
//! pre-dispatch prior-cancel baselines directly in persisted `client_order_id` so
//! local preflight and reconciliation enforce strict identity without extra ledger columns.
use std::collections::BTreeSet;

use crate::{
    adapters::ls::{
        env::LsUsVenue, errors::LsOrderError, order_gate::LsWriteGuard,
        order_validate::ValidatedLsCancel, parse::canonical_ls_order_id,
    },
    core::Market,
    order::IntentKey,
};

pub(crate) const LS_CANCEL_CLIENT_ID_PREFIX: &str = "ls-cxl-";

/// Recorded market/venue metadata parsed from a new-order LS `client_order_id`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LsRecordedOrderTag {
    Kr,
    Us(LsUsVenue),
}

/// Pre-dispatch confirmed-cancel baseline already recorded for the original order before this
/// cancel intent is claimed or transmitted.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LsCancelPriorBaseline {
    pub(crate) confirmed_cancelled: u64,
    pub(crate) cancel_ids: BTreeSet<String>,
}

/// Verified original-order binding parsed from a persisted LS cancel `client_order_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LsCancelClientBinding {
    pub(crate) market: Market,
    pub(crate) us_venue: Option<LsUsVenue>,
    pub(crate) original_order_id: String,
    pub(crate) prior_baseline: Option<LsCancelPriorBaseline>,
}

/// Builds a deterministic, unique LS new-order `client_order_id` embedding market and US venue.
pub(crate) fn ls_new_order_client_order_id(
    market: Market,
    us_venue: Option<LsUsVenue>,
    intent_key: &IntentKey,
) -> Result<String, LsOrderError> {
    let base = intent_key.client_order_id();
    match market {
        Market::Kr => Ok(format!("ls-kr-{base}")),
        Market::Us => {
            let venue =
                us_venue.ok_or_else(|| LsOrderError::pre_send_rejected("ls_us_venue_required"))?;
            Ok(format!("ls-us-{}-{base}", venue.as_mkt_code()))
        }
        Market::Crypto => Err(LsOrderError::pre_send_rejected("unsupported_market")),
    }
}

/// Builds a deterministic LS cancel `client_order_id` prefixed with `"ls-cxl-"` and bound to the
/// verified canonical original order ID, market, US venue, and pre-dispatch prior-cancel baseline.
pub(crate) fn ls_cancel_client_order_id(
    guard: &LsWriteGuard<'_>,
    validated: &ValidatedLsCancel,
    prior: &LsCancelPriorBaseline,
) -> Result<String, LsOrderError> {
    let orig = &validated.canonical_order_id;
    let base = guard.intent_key.client_order_id();
    let prior_seg = format_prior_baseline_segment(prior)?;
    match guard.scope.market {
        Market::Kr => Ok(format!(
            "{LS_CANCEL_CLIENT_ID_PREFIX}kr-{orig}-{prior_seg}-{base}"
        )),
        Market::Us => {
            let venue = validated
                .us_venue
                .ok_or_else(|| LsOrderError::pre_send_rejected("ls_us_venue_required"))?;
            Ok(format!(
                "{LS_CANCEL_CLIENT_ID_PREFIX}us-{}-{orig}-{prior_seg}-{base}",
                venue.as_mkt_code()
            ))
        }
        Market::Crypto => Err(LsOrderError::pre_send_rejected("unsupported_market")),
    }
}

fn format_prior_baseline_segment(prior: &LsCancelPriorBaseline) -> Result<String, LsOrderError> {
    let ids_part = if prior.cancel_ids.is_empty() {
        "none".to_owned()
    } else {
        let mut canonical_ids = Vec::with_capacity(prior.cancel_ids.len());
        for raw in &prior.cancel_ids {
            let id = canonical_ls_order_id(raw)
                .ok_or_else(|| LsOrderError::pre_send_rejected("ls_cancel_invalid_prior_id"))?;
            canonical_ids.push(id);
        }
        format!("i{}", canonical_ids.join("_"))
    };
    Ok(format!("p{}-{ids_part}", prior.confirmed_cancelled))
}

/// Structurally identifies an LS cancel intent record via the `"ls-cxl-"` prefix.
pub(crate) fn is_ls_cancel_client_order_id(client_order_id: &str) -> bool {
    client_order_id.starts_with(LS_CANCEL_CLIENT_ID_PREFIX)
}

/// Extracts persisted market and US venue metadata from an LS new-order `client_order_id`.
/// Returns `None` for pre-seeded legacy records (`qb...`) or cancel intents (`ls-cxl-...`).
pub(crate) fn parse_ls_recorded_order_tag(client_order_id: &str) -> Option<LsRecordedOrderTag> {
    if client_order_id.starts_with("ls-kr-") {
        Some(LsRecordedOrderTag::Kr)
    } else if client_order_id.starts_with("ls-us-81-") {
        Some(LsRecordedOrderTag::Us(LsUsVenue::Nyse))
    } else if client_order_id.starts_with("ls-us-82-") {
        Some(LsRecordedOrderTag::Us(LsUsVenue::Nasdaq))
    } else {
        None
    }
}

/// Parses market, US venue, bound canonical original order ID, and pre-dispatch prior-cancel
/// baseline from an `"ls-cxl-"` ID.
pub(crate) fn parse_ls_cancel_client_binding(
    client_order_id: &str,
) -> Option<LsCancelClientBinding> {
    let rest = client_order_id.strip_prefix(LS_CANCEL_CLIENT_ID_PREFIX)?;
    let (market, us_venue, rem) = if let Some(after_kr) = rest.strip_prefix("kr-") {
        (Market::Kr, None, after_kr)
    } else if let Some(after_us) = rest.strip_prefix("us-") {
        let (mkt_code, after_mkt) = after_us.split_once('-')?;
        let venue = match mkt_code {
            "81" => LsUsVenue::Nyse,
            "82" => LsUsVenue::Nasdaq,
            _ => return None,
        };
        (Market::Us, Some(venue), after_mkt)
    } else {
        return None;
    };
    let (orig_raw, tail) = rem.split_once('-')?;
    let original_order_id = canonical_ls_order_id(orig_raw)?;
    let prior_baseline = parse_cancel_tail(tail)?;
    Some(LsCancelClientBinding {
        market,
        us_venue,
        original_order_id,
        prior_baseline,
    })
}

fn parse_cancel_tail(tail: &str) -> Option<Option<LsCancelPriorBaseline>> {
    if tail.is_empty() {
        return None;
    }
    if !tail.contains('-') {
        return Some(None);
    }
    let (p_part, after_p) = tail.split_once('-')?;
    let confirmed_cancelled = p_part.strip_prefix('p')?.parse::<u64>().ok()?;
    let (ids_part, base) = after_p.split_once('-')?;
    if base.is_empty() || base.contains('-') {
        return None;
    }
    let mut cancel_ids = BTreeSet::new();
    if ids_part != "none" {
        let raw_list = ids_part.strip_prefix('i')?;
        if raw_list.is_empty() {
            return None;
        }
        for item in raw_list.split('_') {
            cancel_ids.insert(canonical_ls_order_id(item)?);
        }
    }
    Some(Some(LsCancelPriorBaseline {
        confirmed_cancelled,
        cancel_ids,
    }))
}
