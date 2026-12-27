//! DBFI read-only paginated KR & US positions, open orders, and transaction history queries.
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed,
};
use serde_json::{json, Map, Value};

use crate::{
    adapters::dbfi::{
        env::validate_dbfi_read_scope,
        http::DbfiTransport,
        read::{us_balance_body, KR_BALANCE_PATH, US_BALANCE_PATH},
        read_parse::{
            currency_for_market, is_valid_yyyymmdd, normalize_input_symbol, utc_yyyymmdd,
        },
        read_parse_account::{parse_kr_position_row, parse_us_position_row},
        read_parse_orders::{parse_kr_order_rows, parse_us_order_rows},
        types::{DbfiExecutionFilter, DbfiHistoryQuery, DbfiOrdersSnapshot, DbfiPositionsSnapshot},
    },
    core::{ConnectorError, Market, Scope, Venue},
    order::OrderSide,
};

pub(crate) const KR_TX_HISTORY_PATH: &str = "/api/v1/trading/kr-stock/inquiry/transaction-history";
pub(crate) const US_TX_HISTORY_PATH: &str =
    "/api/v1/trading/overseas-stock/inquiry/transaction-history";

pub(crate) async fn fetch_positions<C: Clock + ?Sized>(
    transport: &DbfiTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<DbfiPositionsSnapshot>, ConnectorError> {
    validate_dbfi_read_scope(scope, transport.allow_overseas)?;
    let (path, body) = match scope.market {
        Market::Kr => (KR_BALANCE_PATH, json!({ "In": { "QryTpCode": "2" } })),
        Market::Us => (US_BALANCE_PATH, us_balance_body()),
        Market::Crypto => return Err(ConnectorError::unsupported("unsupported_market")),
    };
    let pages = match transport
        .collect_paginated_pages(path, &body, clock, deadline)
        .await
    {
        Observed::Known(p) => p,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let ccy = currency_for_market(scope.market).map_err(ConnectorError::invalid_config)?;
    let mut positions = Vec::new();
    for page in &pages.items {
        let rows = match extract_position_rows(scope.market, page) {
            Ok(r) => r,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        };
        for raw in rows {
            let parsed = match scope.market {
                Market::Kr => parse_kr_position_row(raw, &ccy),
                Market::Us => parse_us_position_row(raw, &ccy),
                Market::Crypto => Err("unsupported_market".to_owned()),
            };
            match parsed {
                Ok(Some(pos)) => positions.push(pos),
                Ok(None) => {}
                Err(reason) => return Ok(Observed::Unknown { reason }),
            }
        }
    }
    Ok(Observed::Known(DbfiPositionsSnapshot {
        provider: Venue::Dbfi,
        market: scope.market,
        positions,
        pages_fetched: pages.pages_fetched,
        observed_at: pages.last_observed_at,
    }))
}

pub(crate) async fn fetch_open_orders<C: Clock + ?Sized>(
    transport: &DbfiTransport,
    scope: &Scope,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<DbfiOrdersSnapshot>, ConnectorError> {
    let today = utc_yyyymmdd(clock.now().map_err(|_| ConnectorError::ClockFailure)?);
    let query = DbfiHistoryQuery {
        start_date: (scope.market == Market::Us).then(|| today.clone()),
        end_date: (scope.market == Market::Us).then_some(today),
        symbol: symbol.map(str::to_owned),
        side: None,
        execution_status: DbfiExecutionFilter::Unfilled,
    };
    fetch_order_history_inner(transport, scope, &query, true, clock, deadline).await
}

pub(crate) async fn fetch_transaction_history<C: Clock + ?Sized>(
    transport: &DbfiTransport,
    scope: &Scope,
    query: &DbfiHistoryQuery,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<DbfiOrdersSnapshot>, ConnectorError> {
    fetch_order_history_inner(transport, scope, query, false, clock, deadline).await
}

pub(crate) async fn fetch_raw_history_pages<C: Clock + ?Sized>(
    transport: &DbfiTransport,
    market: Market,
    query: &DbfiHistoryQuery,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<(Vec<Map<String, Value>>, usize, UtcInstant)>, ConnectorError> {
    let filter_sym = match &query.symbol {
        Some(raw) => Some(
            normalize_input_symbol(market, raw)
                .ok_or_else(|| ConnectorError::unsupported("dbfi_invalid_symbol"))?,
        ),
        None => None,
    };
    let side_code = match query.side {
        None => "0",
        Some(OrderSide::Sell) => "1",
        Some(OrderSide::Buy) => "2",
    };
    let exec_code = query.execution_status.as_wire_code();
    let (path, body) = match market {
        Market::Kr => (
            KR_TX_HISTORY_PATH,
            json!({
                "In": {
                    "ExecYn": exec_code,
                    "BnsTpCode": side_code,
                    "IsuTpCode": "0",
                    "QryTp": "0",
                    "TrdMktCode": "0",
                    "SorTpYn": "2",
                }
            }),
        ),
        Market::Us => {
            let (start, end) =
                validate_us_dates(query.start_date.as_deref(), query.end_date.as_deref())?;
            (
                US_TX_HISTORY_PATH,
                json!({
                    "In": {
                        "QrySrtDt": start,
                        "QryEndDt": end,
                        "AstkIsuNo": filter_sym.as_deref().unwrap_or(""),
                        "AstkBnsTpCode": side_code,
                        "OrdxctTpCode": exec_code,
                        "StnlnTpCode": "0",
                        "QryTpCode": "0",
                        "OnlineYn": "0",
                        "CvrgOrdYn": "0",
                        "WonFcurrTpCode": "2",
                    }
                }),
            )
        }
        Market::Crypto => return Err(ConnectorError::unsupported("unsupported_market")),
    };
    let pages = match transport
        .collect_paginated_pages(path, &body, clock, deadline)
        .await
    {
        Observed::Known(p) => p,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    Ok(Observed::Known((
        pages.items,
        pages.pages_fetched,
        pages.last_observed_at,
    )))
}

async fn fetch_order_history_inner<C: Clock + ?Sized>(
    transport: &DbfiTransport,
    scope: &Scope,
    query: &DbfiHistoryQuery,
    open_only: bool,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<DbfiOrdersSnapshot>, ConnectorError> {
    validate_dbfi_read_scope(scope, transport.allow_overseas)?;
    let filter_sym = match &query.symbol {
        Some(raw) => Some(
            normalize_input_symbol(scope.market, raw)
                .ok_or_else(|| ConnectorError::unsupported("dbfi_invalid_symbol"))?,
        ),
        None => None,
    };
    let (pages, pages_fetched, observed_at) =
        match fetch_raw_history_pages(transport, scope.market, query, clock, deadline).await? {
            Observed::Known(tuple) => tuple,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
    let raw_rows = match collect_history_row_maps(scope.market, &pages) {
        Ok(r) => r,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let ccy = currency_for_market(scope.market).map_err(ConnectorError::invalid_config)?;
    let orders = match scope.market {
        Market::Kr => parse_kr_order_rows(&raw_rows, filter_sym.as_deref(), open_only, &ccy),
        Market::Us => parse_us_order_rows(&raw_rows, filter_sym.as_deref(), open_only, &ccy),
        Market::Crypto => Err("unsupported_market".to_owned()),
    };
    match orders {
        Ok(orders) => Ok(Observed::Known(DbfiOrdersSnapshot {
            provider: Venue::Dbfi,
            market: scope.market,
            orders,
            pages_fetched,
            observed_at,
        })),
        Err(reason) => Ok(Observed::Unknown { reason }),
    }
}

pub(crate) fn collect_history_row_maps(
    market: Market,
    pages: &[Map<String, Value>],
) -> Result<Vec<&Map<String, Value>>, String> {
    let mut rows = Vec::new();
    for page in pages {
        let arr = match market {
            Market::Kr => page
                .get("Out1")
                .and_then(Value::as_array)
                .ok_or_else(|| "dbfi_kr_history_missing_out1".to_owned())?,
            Market::Us => page
                .get("Out")
                .and_then(Value::as_array)
                .or_else(|| page.get("Out1").and_then(Value::as_array))
                .ok_or_else(|| "dbfi_us_history_missing_out".to_owned())?,
            Market::Crypto => return Err("unsupported_market".to_owned()),
        };
        for item in arr {
            let obj = item
                .as_object()
                .ok_or_else(|| "dbfi_history_non_object_row".to_owned())?;
            rows.push(obj);
        }
    }
    Ok(rows)
}

fn extract_position_rows(market: Market, page: &Map<String, Value>) -> Result<&[Value], String> {
    match market {
        Market::Kr => page
            .get("Out1")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .ok_or_else(|| "dbfi_kr_positions_missing_out1".to_owned()),
        Market::Us => {
            if let Some(value) = page.get("Out2") {
                value
                    .as_array()
                    .map(Vec::as_slice)
                    .ok_or_else(|| "dbfi_us_positions_missing_out2".to_owned())
            } else if let Some(arr) = page.get("Out1").and_then(Value::as_array) {
                let is_stock_list = arr.first().is_none_or(|v| {
                    v.as_object()
                        .is_some_and(|o| o.contains_key("AstkIsuNo") || o.contains_key("SymCode"))
                });
                if is_stock_list {
                    Ok(arr.as_slice())
                } else {
                    Err("dbfi_us_positions_missing_out2".to_owned())
                }
            } else {
                Err("dbfi_us_positions_missing_out2".to_owned())
            }
        }
        Market::Crypto => Err("unsupported_market".to_owned()),
    }
}

fn validate_us_dates<'a>(
    start: Option<&'a str>,
    end: Option<&'a str>,
) -> Result<(&'a str, &'a str), ConnectorError> {
    let (Some(s), Some(e)) = (start, end) else {
        return Err(ConnectorError::invalid_config(
            "dbfi_us_history_dates_required",
        ));
    };
    if !is_valid_yyyymmdd(s) || !is_valid_yyyymmdd(e) || s > e {
        return Err(ConnectorError::invalid_config(
            "dbfi_us_invalid_history_dates",
        ));
    }
    Ok((s, e))
}
