//! NH reconcile order-ID modes: exact `mkt:`/`us:` linkage, or (KR `unknown` ledger orders only)
//! unique day-scope linkage when no exchange order number was ever received.
use crate::{
    adapters::nh::{
        json::NhJsonObject,
        order_parse::{parse_kr_itg_order_id, parse_prefixed_order_id},
        read_parse::{parse_optional_parent_order_no, parse_order_number_preserving_zeros},
    },
    core::{ConnectorError, Market},
    order::LedgerState,
};

/// Compare numeric order numbers only inside their own NH namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum KrNumber {
    Market(u64),
    Integrated(u64),
}

impl KrNumber {
    pub(super) fn parse(id: &str) -> Option<Self> {
        parse_prefixed_order_id(Market::Kr, id)
            .map(|(_, n)| Self::Market(n))
            .or_else(|| parse_kr_itg_order_id(id).map(|(_, n)| Self::Integrated(n)))
    }
}

/// How a reconcile target identifies its broker order.
pub(crate) enum OrderIdMatch {
    /// Exact `mkt:<digits>` (KR) or `us:<digits>` (US) order ID, preserved verbatim.
    Exact {
        exact_order_id: String,
        order_no_u64: u64,
    },
    /// KR `unknown` order with no `mkt:` ID: only a unique unassigned row matching the original terms may
    /// match, optionally pinned to an `itg:<digits>` hint.
    UnknownByScope { expected_itg_no: Option<u64> },
}

impl OrderIdMatch {
    pub(crate) fn exact_order_id(&self) -> Option<&str> {
        match self {
            Self::Exact { exact_order_id, .. } => Some(exact_order_id),
            Self::UnknownByScope { .. } => None,
        }
    }

    pub(crate) fn exact_order_no(&self) -> Option<u64> {
        match self {
            Self::Exact { order_no_u64, .. } => Some(*order_no_u64),
            Self::UnknownByScope { .. } => None,
        }
    }

    /// Day-scope matching is only allowed for ledger orders that never got an exchange order ID.
    pub(crate) fn permits_ledger_state(&self, state: &LedgerState) -> bool {
        match self {
            Self::Exact { .. } => true,
            Self::UnknownByScope { .. } => matches!(state, LedgerState::Unknown { .. }),
        }
    }
}

/// Parses the caller's order ID. US stays strictly `us:<digits>`; KR accepts `mkt:<digits>`,
/// an empty ID, or an `itg:<digits>` hint (the latter two select day-scope matching).
pub(crate) fn parse_order_id_match(
    market: Market,
    raw: &str,
) -> Result<OrderIdMatch, ConnectorError> {
    if market == Market::Kr {
        if raw.is_empty() {
            return Ok(OrderIdMatch::UnknownByScope {
                expected_itg_no: None,
            });
        }
        if let Some((_, itg_num)) = parse_kr_itg_order_id(raw) {
            return Ok(OrderIdMatch::UnknownByScope {
                expected_itg_no: Some(itg_num),
            });
        }
    }
    let (exact_order_id, order_no_u64) = parse_prefixed_order_id(market, raw)
        .ok_or_else(|| ConnectorError::invalid_config("nh_invalid_reconcile_order_id"))?;
    Ok(OrderIdMatch::Exact {
        exact_order_id,
        order_no_u64,
    })
}

/// The single day-scope row and the ledger `vendor_id` derived from it.
pub(crate) struct ScopeMatch<'a> {
    pub(crate) row: &'a NhJsonObject,
    pub(crate) vendor_id: String,
}

/// Selects from unassigned originals matching the ledger-bound KR terms. Zero rows is
/// `nh_reconcile_order_not_found`; two or more (or an `itg:` hint that differs from the only
/// row) is `nh_kr_order_linkage_ambiguous`. The `vendor_id` is `mkt:<raw>` when the row carries
/// a valid `mkt_orr_no`, otherwise `itg:<raw>`.
pub(crate) fn select_unknown_scope_row<'a>(
    expected_itg_no: Option<u64>,
    scope_rows: &[&'a NhJsonObject],
) -> Result<ScopeMatch<'a>, String> {
    let row: &'a NhJsonObject = match scope_rows {
        [] => return Err("nh_reconcile_order_not_found".to_owned()),
        [only] => only,
        _ => return Err("nh_kr_order_linkage_ambiguous".to_owned()),
    };
    let (itg_raw, itg_num) = parse_order_number_preserving_zeros(row.get("itg_orr_no"), 11)
        .ok_or_else(|| "nh_kr_order_invalid_itg_orr_no".to_owned())?;
    if expected_itg_no.is_some_and(|expected| expected != itg_num) {
        return Err("nh_kr_order_linkage_ambiguous".to_owned());
    }
    let mkt_no = parse_optional_parent_order_no(row.get("mkt_orr_no"), 10)
        .map_err(|_| "nh_reconcile_kr_invalid_mkt_no".to_owned())?;
    let vendor_id = match mkt_no {
        Some((mkt_raw, _)) => format!("mkt:{mkt_raw}"),
        None => format!("itg:{itg_raw}"),
    };
    Ok(ScopeMatch { row, vendor_id })
}
