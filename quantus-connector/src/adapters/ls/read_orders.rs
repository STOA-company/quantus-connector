//! Paginated LS Securities KR/US positions (`t0424`/`COSOQ00201`) and orders (`t0425`/`COSAQ00102`).
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed,
};
use serde_json::{json, Map, Value};

use crate::{
    adapters::ls::{
        env::{
            resolve_us_venue, validate_ls_read_scope, verify_ls_account_binding, LsUsVenue,
            ACCOUNT_REF_MISMATCH_REASON,
        },
        http::LsTransport,
        http_pages::{collect_cts_paginated, collect_header_paginated, LsCtsPageSpec},
        parse::{is_valid_yyyymmdd, normalize_input_symbol},
        read::{KR_ACCNO_PATH, US_ACCNO_PATH},
        read_parse::extract_us_block_rows,
        read_parse_orders::{parse_kr_order_pages, parse_us_order_pages},
        read_parse_positions::{parse_kr_positions_pages, parse_us_positions_pages},
        types::{LsOrdersQuery, LsOrdersSnapshot, LsPositionsSnapshot},
    },
    core::{ConnectorError, Market, Scope, Venue},
};

pub(crate) async fn fetch_positions<C: Clock + ?Sized>(
    transport: &LsTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<LsPositionsSnapshot>, ConnectorError> {
    validate_ls_read_scope(scope, transport.allow_overseas)?;
    if let Err(reason) = verify_ls_account_binding(scope, transport.account_ref()) {
        return Ok(Observed::Unknown { reason });
    }
    match scope.market {
        Market::Kr => {
            let mut base = Map::new();
            base.insert("prcgb".to_owned(), Value::String("1".to_owned()));
            base.insert("chegb".to_owned(), Value::String("2".to_owned()));
            base.insert("dangb".to_owned(), Value::String("0".to_owned()));
            base.insert("charge".to_owned(), Value::String("0".to_owned()));
            let spec = LsCtsPageSpec {
                path: KR_ACCNO_PATH,
                tr_cd: "t0424",
                in_block_key: "t0424InBlock",
                out_block_key: "t0424OutBlock",
                cursor_field: "cts_expcode",
                base_in_block: base,
            };
            let pages = match collect_cts_paginated(transport, &spec, clock, deadline).await {
                Observed::Known(p) => p,
                Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
            };
            match parse_kr_positions_pages(&pages.items) {
                Ok(positions) => Ok(Observed::Known(LsPositionsSnapshot {
                    provider: Venue::Ls,
                    market: Market::Kr,
                    positions,
                    pages_fetched: pages.pages_fetched,
                    observed_at: pages.last_observed_at,
                })),
                Err(reason) => Ok(Observed::Unknown { reason }),
            }
        }
        Market::Us => {
            let body = json!({
                "COSOQ00201InBlock1": {
                    "RecCnt": 1,
                    "BaseDt": "",
                    "CrcyCode": "USD",
                    "AstkBalTpCode": "10",
                }
            });
            let pages = match collect_header_paginated(
                transport,
                US_ACCNO_PATH,
                "COSOQ00201",
                &body,
                clock,
                deadline,
            )
            .await
            {
                Observed::Known(p) => p,
                Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
            };
            match parse_us_positions_pages(&pages.items) {
                Ok(positions) => Ok(Observed::Known(LsPositionsSnapshot {
                    provider: Venue::Ls,
                    market: Market::Us,
                    positions,
                    pages_fetched: pages.pages_fetched,
                    observed_at: pages.last_observed_at,
                })),
                Err(reason) => Ok(Observed::Unknown { reason }),
            }
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

pub(crate) async fn fetch_orders<C: Clock + ?Sized>(
    transport: &LsTransport,
    scope: &Scope,
    query: &LsOrdersQuery,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<LsOrdersSnapshot>, ConnectorError> {
    validate_ls_read_scope(scope, transport.allow_overseas)?;
    let filter_sym = match &query.symbol {
        Some(raw) => Some(
            normalize_input_symbol(scope.market, raw)
                .ok_or_else(|| ConnectorError::unsupported("ls_invalid_symbol"))?,
        ),
        None => None,
    };
    if transport
        .account_ref()
        .is_some_and(|bound| bound != scope.account_ref)
    {
        return Ok(Observed::Unknown {
            reason: ACCOUNT_REF_MISMATCH_REASON.to_owned(),
        });
    }
    match scope.market {
        Market::Kr => {
            if let Err(reason) = verify_ls_account_binding(scope, transport.account_ref()) {
                return Ok(Observed::Unknown { reason });
            }
            fetch_kr_orders(transport, filter_sym.as_deref(), clock, deadline).await
        }
        Market::Us => {
            let venue = resolve_us_venue(transport.us_venue, query.us_venue)?;
            let ord_dt = resolve_explicit_us_ord_dt(transport, query.ord_dt.as_deref())?;
            if let Err(reason) = verify_ls_account_binding(scope, transport.account_ref()) {
                return Ok(Observed::Unknown { reason });
            }
            fetch_us_orders(
                transport,
                venue,
                &ord_dt,
                filter_sym.as_deref(),
                clock,
                deadline,
            )
            .await
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

async fn fetch_kr_orders<C: Clock + ?Sized>(
    transport: &LsTransport,
    filter_sym: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<LsOrdersSnapshot>, ConnectorError> {
    let (pages, pages_fetched, observed_at) =
        match fetch_raw_kr_order_pages(transport, filter_sym, clock, deadline).await {
            Observed::Known(tuple) => tuple,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
    match parse_kr_order_pages(&pages, filter_sym) {
        Ok(orders) => Ok(Observed::Known(LsOrdersSnapshot {
            provider: Venue::Ls,
            market: Market::Kr,
            orders,
            pages_fetched,
            observed_at,
        })),
        Err(reason) => Ok(Observed::Unknown { reason }),
    }
}

async fn fetch_us_orders<C: Clock + ?Sized>(
    transport: &LsTransport,
    venue: LsUsVenue,
    ord_dt: &str,
    filter_sym: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<LsOrdersSnapshot>, ConnectorError> {
    let (pages, pages_fetched, observed_at) =
        match fetch_raw_us_order_pages(transport, venue, ord_dt, filter_sym, clock, deadline).await
        {
            Observed::Known(tuple) => tuple,
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        };
    match parse_us_order_pages(
        &pages,
        venue,
        transport.bound_account.as_deref(),
        filter_sym,
    ) {
        Ok(orders) => Ok(Observed::Known(LsOrdersSnapshot {
            provider: Venue::Ls,
            market: Market::Us,
            orders,
            pages_fetched,
            observed_at,
        })),
        Err(reason) => Ok(Observed::Unknown { reason }),
    }
}

pub(crate) fn resolve_explicit_us_ord_dt(
    transport: &LsTransport,
    requested: Option<&str>,
) -> Result<String, ConnectorError> {
    let chosen = match (transport.order_date.as_deref(), requested) {
        (Some(cfg), Some(req)) if cfg != req => {
            return Err(ConnectorError::invalid_config("ls_us_ord_dt_mismatch"));
        }
        (Some(cfg), _) => cfg,
        (None, Some(req)) => req,
        (None, None) => {
            return Err(ConnectorError::invalid_config(
                "ls_us_explicit_ord_dt_required",
            ));
        }
    };
    if !is_valid_yyyymmdd(chosen) {
        return Err(ConnectorError::invalid_config("invalid_ls_order_date"));
    }
    Ok(chosen.to_owned())
}

pub(crate) async fn fetch_raw_kr_order_pages<C: Clock + ?Sized>(
    transport: &LsTransport,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Observed<(Vec<Map<String, Value>>, usize, UtcInstant)> {
    let mut base = Map::new();
    base.insert(
        "expcode".to_owned(),
        Value::String(symbol.unwrap_or("").to_owned()),
    );
    base.insert("chegb".to_owned(), Value::String("0".to_owned()));
    base.insert("medosu".to_owned(), Value::String("0".to_owned()));
    base.insert("sortgb".to_owned(), Value::String("2".to_owned()));
    let spec = LsCtsPageSpec {
        path: KR_ACCNO_PATH,
        tr_cd: "t0425",
        in_block_key: "t0425InBlock",
        out_block_key: "t0425OutBlock",
        cursor_field: "cts_ordno",
        base_in_block: base,
    };
    match collect_cts_paginated(transport, &spec, clock, deadline).await {
        Observed::Known(p) => Observed::Known((p.items, p.pages_fetched, p.last_observed_at)),
        Observed::Unknown { reason } => Observed::Unknown { reason },
    }
}

pub(crate) async fn fetch_raw_us_order_pages<C: Clock + ?Sized>(
    transport: &LsTransport,
    venue: LsUsVenue,
    ord_dt: &str,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Observed<(Vec<Map<String, Value>>, usize, UtcInstant)> {
    let body = json!({
        "COSAQ00102InBlock1": {
            "RecCnt": 1,
            "QryTpCode": "1",
            "BkseqTpCode": "2",
            "OrdMktCode": venue.as_mkt_code(),
            "BnsTpCode": "0",
            "IsuNo": symbol.unwrap_or(""),
            "SrtOrdNo": 0,
            "OrdDt": ord_dt,
            "ExecYn": "0",
            "CrcyCode": "USD",
            "ThdayBnsAppYn": "0",
            "LoanBalHldYn": "0",
        }
    });
    match collect_header_paginated(
        transport,
        US_ACCNO_PATH,
        "COSAQ00102",
        &body,
        clock,
        deadline,
    )
    .await
    {
        Observed::Known(p) => Observed::Known((p.items, p.pages_fetched, p.last_observed_at)),
        Observed::Unknown { reason } => Observed::Unknown { reason },
    }
}

pub(crate) fn collect_kr_order_rows(
    pages: &[Map<String, Value>],
) -> Result<Vec<&Map<String, Value>>, String> {
    let mut rows = Vec::new();
    for page in pages {
        let arr = page
            .get("t0425OutBlock1")
            .and_then(Value::as_array)
            .ok_or_else(|| "ls_invalid_t0425OutBlock1".to_owned())?;
        for item in arr {
            rows.push(
                item.as_object()
                    .ok_or_else(|| "ls_invalid_t0425_row".to_owned())?,
            );
        }
    }
    Ok(rows)
}

pub(crate) fn collect_us_order_rows(
    pages: &[Map<String, Value>],
) -> Result<Vec<&Map<String, Value>>, String> {
    let mut rows = Vec::new();
    for page in pages {
        rows.extend(extract_us_block_rows(page, "COSAQ00102OutBlock3")?);
    }
    Ok(rows)
}
