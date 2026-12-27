//! KIS US mock order ledger (`VTTS3035R`) open orders and date-disambiguated status lookup.
use std::collections::BTreeSet;

use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed, Price, Qty,
};

use crate::{
    adapters::kis::{
        us_ledger_wire::fetch_us_mock_ledger,
        wire::{is_valid_us_symbol, validate_mock_scope, validate_yyyymmdd, KisTransport},
        KisOrderStatus,
    },
    core::{ConnectorError, Market, Scope, Venue},
};

/// Explicit date range (`ORD_STRT_DT`..`ORD_END_DT`) for querying KIS US mock ledger `VTTS3035R`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KisUsLedgerWindow {
    pub start_date: String,
    pub end_date: String,
}

impl KisUsLedgerWindow {
    pub fn new(start_date: impl Into<String>, end_date: impl Into<String>) -> Self {
        Self {
            start_date: start_date.into(),
            end_date: end_date.into(),
        }
    }
}

/// Target order lookup against KIS US mock ledger `VTTS3035R`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KisUsOrderLookup {
    pub order_id: String,
    pub symbol: String,
    pub order_date: Option<String>,
}

impl KisUsOrderLookup {
    pub fn new(order_id: impl Into<String>, symbol: impl Into<String>) -> Self {
        Self {
            order_id: order_id.into(),
            symbol: symbol.into(),
            order_date: None,
        }
    }

    pub fn with_order_date(mut self, order_date: impl Into<String>) -> Self {
        self.order_date = Some(order_date.into());
        self
    }
}

/// Verified US mock order row parsed from KIS `VTTS3035R` `output`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KisUsOrderRow {
    pub order_id: String,
    pub original_order_id: String,
    pub symbol: String,
    pub order_date: Option<String>,
    pub order_time: String,
    pub branch_code: Option<String>,
    pub exchange_code: String,
    pub rvse_cncl_dvsn: String,
    pub order_qty: Qty,
    pub filled_qty: Qty,
    pub remaining_qty: Qty,
    pub fill_price: Option<Price>,
    pub status: KisOrderStatus,
}

/// Snapshot of open original orders from KIS US mock ledger `VTTS3035R`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KisUsOpenOrdersSnapshot {
    pub provider: Venue,
    pub market: Market,
    pub orders: Vec<KisUsOrderRow>,
    pub pages_fetched: usize,
    pub observed_at: UtcInstant,
}

pub(crate) async fn fetch_us_mock_open_orders<C: Clock + ?Sized>(
    transport: &KisTransport,
    scope: &Scope,
    symbol: Option<&str>,
    window: Option<&KisUsLedgerWindow>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KisUsOpenOrdersSnapshot>, ConnectorError> {
    validate_mock_scope(scope, Market::Us)?;
    if let Some(sym) = symbol {
        if !is_valid_us_symbol(sym) {
            return Err(ConnectorError::unsupported("invalid_us_stock_symbol"));
        }
    }
    let ledger = match fetch_us_mock_ledger(transport, window, clock, deadline).await? {
        Observed::Known(ledger) => ledger,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };

    let orders = ledger
        .rows
        .into_iter()
        .filter(|entry| entry.row.rvse_cncl_dvsn != "02" && entry.remaining_u64 > 0)
        .filter(|entry| symbol.is_none_or(|sym| entry.row.symbol == sym))
        .map(|entry| entry.row)
        .collect();

    Ok(Observed::Known(KisUsOpenOrdersSnapshot {
        provider: Venue::Kis,
        market: Market::Us,
        orders,
        pages_fetched: ledger.pages_fetched,
        observed_at: ledger.observed_at,
    }))
}

pub(crate) async fn fetch_us_mock_order_status<C: Clock + ?Sized>(
    transport: &KisTransport,
    scope: &Scope,
    lookup: &KisUsOrderLookup,
    window: Option<&KisUsLedgerWindow>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KisUsOrderRow>, ConnectorError> {
    validate_mock_scope(scope, Market::Us)?;
    validate_us_lookup(lookup)?;
    let ledger = match fetch_us_mock_ledger(transport, window, clock, deadline).await? {
        Observed::Known(ledger) => ledger,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };

    let candidates: Vec<KisUsOrderRow> = ledger
        .rows
        .into_iter()
        .filter(|entry| {
            entry.row.rvse_cncl_dvsn != "02"
                && entry.row.order_id == lookup.order_id
                && entry.row.symbol == lookup.symbol
        })
        .map(|entry| entry.row)
        .collect();

    if lookup.order_date.is_none() {
        let distinct_dates: BTreeSet<Option<&str>> = candidates
            .iter()
            .map(|row| row.order_date.as_deref())
            .collect();
        if distinct_dates.len() > 1 {
            return Ok(Observed::Unknown {
                reason: "kis_us_ambiguous_order_date".to_owned(),
            });
        }
    }

    let matched: Vec<KisUsOrderRow> = candidates
        .into_iter()
        .filter(|row| match &lookup.order_date {
            Some(expected_date) => row.order_date.as_deref() == Some(expected_date.as_str()),
            None => true,
        })
        .collect();

    match matched.as_slice() {
        [] => Ok(Observed::Unknown {
            reason: "kis_us_order_not_found".to_owned(),
        }),
        [single] => Ok(Observed::Known(single.clone())),
        _ => Ok(Observed::Unknown {
            reason: "kis_us_ambiguous_order_match".to_owned(),
        }),
    }
}

fn validate_us_lookup(lookup: &KisUsOrderLookup) -> Result<(), ConnectorError> {
    if lookup.order_id.trim().is_empty() || lookup.order_id.trim() != lookup.order_id {
        return Err(ConnectorError::invalid_config("invalid_kis_order_id"));
    }
    if !is_valid_us_symbol(&lookup.symbol) {
        return Err(ConnectorError::unsupported("invalid_us_stock_symbol"));
    }
    if let Some(date) = &lookup.order_date {
        if !validate_yyyymmdd(date) {
            return Err(ConnectorError::invalid_config("invalid_kis_order_date"));
        }
    }
    Ok(())
}
