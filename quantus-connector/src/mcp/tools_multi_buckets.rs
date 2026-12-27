//! Multi-venue spread tracking, currency/semantics bucket aggregation, and error classification.
use std::collections::BTreeMap;

use qb_types::{Currency, Money};
use rust_decimal::Decimal;
use serde_json::{json, Value};

use crate::{
    core::ConnectorError,
    mcp::{policy::McpReadMode, protocol::McpRpcError, tools_multi_targets::BalanceTarget},
};

pub(crate) struct CurrencySpread {
    pub(crate) min_price: Decimal,
    pub(crate) min_venue: String,
    pub(crate) max_price: Decimal,
    pub(crate) max_venue: String,
    pub(crate) quoted_count: usize,
}

pub(crate) struct BalanceBucket {
    pub(crate) free: Money,
    pub(crate) locked: Money,
    pub(crate) venues: Vec<String>,
}

pub(crate) fn update_spread(
    spreads: &mut BTreeMap<String, CurrencySpread>,
    currency: &str,
    price: Decimal,
    venue: &str,
) {
    match spreads.get_mut(currency) {
        Some(entry) => {
            entry.quoted_count += 1;
            if price < entry.min_price {
                entry.min_price = price;
                entry.min_venue = venue.to_owned();
            }
            if price > entry.max_price {
                entry.max_price = price;
                entry.max_venue = venue.to_owned();
            }
        }
        None => {
            spreads.insert(
                currency.to_owned(),
                CurrencySpread {
                    min_price: price,
                    min_venue: venue.to_owned(),
                    max_price: price,
                    max_venue: venue.to_owned(),
                    quoted_count: 1,
                },
            );
        }
    }
}

pub(crate) fn format_spreads(spreads: BTreeMap<String, CurrencySpread>) -> Vec<Value> {
    spreads
        .into_iter()
        .map(|(ccy, s)| {
            let spread = s
                .max_price
                .checked_sub(s.min_price)
                .map(|d| d.normalize().to_string());
            json!({
                "currency": ccy,
                "quoted_count": s.quoted_count,
                "min_venue": s.min_venue,
                "min_price": s.min_price.normalize().to_string(),
                "max_venue": s.max_venue,
                "max_price": s.max_price.normalize().to_string(),
                "spread": spread,
            })
        })
        .collect()
}

pub(crate) fn accumulate_bucket<K: Ord>(
    map: &mut BTreeMap<K, BalanceBucket>,
    key: K,
    currency: &Currency,
    free: &Money,
    locked: &Money,
    venue: &str,
) -> Result<(), McpRpcError> {
    match map.get_mut(&key) {
        Some(bucket) => {
            bucket.free = bucket
                .free
                .checked_add(free)
                .map_err(|_| McpRpcError::invalid_params("mcp_balance_arithmetic_overflow"))?;
            bucket.locked = bucket
                .locked
                .checked_add(locked)
                .map_err(|_| McpRpcError::invalid_params("mcp_balance_arithmetic_overflow"))?;
            if !bucket.venues.iter().any(|v| v == venue) {
                bucket.venues.push(venue.to_owned());
            }
        }
        None => {
            let zero = Money::parse("0", currency.clone())
                .map_err(|_| McpRpcError::invalid_params("mcp_invalid_currency"))?;
            let next_free = zero
                .checked_add(free)
                .map_err(|_| McpRpcError::invalid_params("mcp_balance_arithmetic_overflow"))?;
            let next_locked = zero
                .checked_add(locked)
                .map_err(|_| McpRpcError::invalid_params("mcp_balance_arithmetic_overflow"))?;
            map.insert(
                key,
                BalanceBucket {
                    free: next_free,
                    locked: next_locked,
                    venues: vec![venue.to_owned()],
                },
            );
        }
    }
    Ok(())
}

pub(crate) fn format_per_venue_buckets(
    buckets: BTreeMap<(String, String, String), BalanceBucket>,
) -> Result<Vec<Value>, McpRpcError> {
    let mut out = Vec::with_capacity(buckets.len());
    for ((currency, venue, semantics), bucket) in buckets {
        let total = bucket
            .free
            .checked_add(&bucket.locked)
            .map_err(|_| McpRpcError::invalid_params("mcp_balance_arithmetic_overflow"))?;
        out.push(json!({
            "currency": currency,
            "venue": venue,
            "semantics": semantics,
            "free": bucket.free.amount(),
            "locked": bucket.locked.amount(),
            "total": total.amount(),
        }));
    }
    Ok(out)
}

pub(crate) fn format_ccy_semantics_totals(
    totals: BTreeMap<(String, String), BalanceBucket>,
    incomplete: bool,
) -> Result<Vec<Value>, McpRpcError> {
    let mut out = Vec::with_capacity(totals.len());
    for ((currency, semantics), bucket) in totals {
        let total = bucket
            .free
            .checked_add(&bucket.locked)
            .map_err(|_| McpRpcError::invalid_params("mcp_balance_arithmetic_overflow"))?;
        out.push(json!({
            "currency": currency,
            "semantics": semantics,
            "venues": bucket.venues,
            "free": bucket.free.amount(),
            "locked": bucket.locked.amount(),
            "total": total.amount(),
            "incomplete": incomplete,
        }));
    }
    Ok(out)
}

pub(crate) fn record_unconfirmed(
    venue_results: &mut Vec<Value>,
    unconfirmed_venues: &mut Vec<Value>,
    target: &BalanceTarget,
    mode: McpReadMode,
    status: &str,
    reason: String,
) {
    venue_results.push(json!({
        "venue": target.venue.as_wire_str(),
        "market": target.market.as_wire_str(),
        "product": target.product.as_wire_str(),
        "mode": mode.as_wire_str(),
        "status": status,
        "reason": reason,
    }));
    unconfirmed_venues.push(json!({
        "venue": target.venue.as_wire_str(),
        "status": status,
        "reason": reason,
    }));
}

pub(crate) fn classify_err(err: ConnectorError) -> (&'static str, String) {
    match err {
        ConnectorError::Unsupported { reason } => ("unsupported", reason),
        ConnectorError::InvalidConfig { reason } => ("unsupported", reason),
        ConnectorError::WriteDisabled { reason } => ("unsupported", reason),
        ConnectorError::ClockFailure => ("unknown", "clock_failure".to_owned()),
    }
}

pub(crate) fn overall_status(ok: usize, unknown: usize, unsupported: usize) -> &'static str {
    if ok > 0 && unknown == 0 && unsupported == 0 {
        "ok"
    } else if ok > 0 {
        "partial"
    } else if unknown > 0 {
        "unknown"
    } else {
        "unsupported"
    }
}
