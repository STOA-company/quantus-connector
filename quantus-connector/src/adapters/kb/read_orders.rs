//! Read-only paginated KB order listing (`SSQM2341` for KR, `SPQM2204` for US).
use std::collections::{BTreeMap, BTreeSet};

use qb_types::{
    time::{Clock, Deadline},
    Currency, Observed,
};
use serde_json::{Map, Value};

use crate::{
    adapters::kb::{
        env::{is_valid_kb_order_no, kb_ledger_date, normalize_kb_symbol, KbUsVenue},
        http::{KbPageSpec, KbTransport},
        parse::{
            classify_kb_quantity_status, currency_for_kb_market, decimal_to_price,
            parse_nonneg_whole, parse_optional_price, u64_to_qty,
        },
        read_extra::resolve_kb_response_symbol,
        read_orders_cancel::{
            aggregate_confirmed_cancels, build_order_list_query, extract_kr_confirmed_cancel,
            extract_us_confirmed_cancel, has_kr_rejection_marker, has_us_rejection_marker,
            ConfirmedCancelMap, ParsedKbOrderEntry,
        },
        types::{KbOrderRow, KbOrdersSnapshot},
    },
    core::{ConnectorError, Market, Mode, Scope},
    order::OrderSide,
};

pub(crate) struct KbOrdersDetailed {
    pub(crate) snapshot: KbOrdersSnapshot,
    pub(crate) confirmed_cancels: ConfirmedCancelMap,
}

/// Queries all pages of KB day orders (`SSQM2341` for KR, `SPQM2204` for US).
///
/// Preserves exact verbatim `ordr_no` (including leading zeros such as `"0008901"`),
/// rejects duplicate `ordr_no` identities, aggregates broker-confirmed child cancels,
/// and maps KR ISIN codes via `SIQM4900`.
pub(crate) async fn fetch_kb_orders<C: Clock + ?Sized>(
    transport: &KbTransport,
    scope: &Scope,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KbOrdersSnapshot>, ConnectorError> {
    match fetch_kb_orders_detailed(transport, scope, symbol, clock, deadline).await? {
        Observed::Known(detailed) => Ok(Observed::Known(detailed.snapshot)),
        Observed::Unknown { reason } => Ok(Observed::Unknown { reason }),
    }
}

pub(crate) async fn fetch_kb_orders_detailed<C: Clock + ?Sized>(
    transport: &KbTransport,
    scope: &Scope,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KbOrdersDetailed>, ConnectorError> {
    transport.validate_read_scope(scope)?;
    let wanted = match symbol {
        Some(raw) => Some(
            normalize_kb_symbol(scope.market, raw)
                .ok_or_else(|| ConnectorError::unsupported("kb_invalid_symbol"))?,
        ),
        None => None,
    };
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let order_date = kb_ledger_date(scope.market, transport.order_date.as_deref(), now);
    let currency = currency_for_kb_market(scope.market).map_err(ConnectorError::invalid_config)?;
    let query = build_order_list_query(scope.market, &order_date)?;
    let spec = KbPageSpec {
        tr: query.tr,
        base_body: &query.body,
        block_key: query.block_key,
        count_key: query.count_key,
    };
    let collected = match transport
        .collect_kb_pages(scope.mode, spec, |_| Ok(()), clock, deadline)
        .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let entries = match parse_all_order_entries(
        transport,
        scope,
        &collected.items,
        &currency,
        deadline,
    )
    .await
    {
        Ok(rows) => rows,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let aggregated = match aggregate_confirmed_cancels(entries, wanted.as_deref()) {
        Ok(res) => res,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    Ok(Observed::Known(KbOrdersDetailed {
        snapshot: KbOrdersSnapshot {
            market: scope.market,
            order_date,
            orders: aggregated.orders,
            pages_fetched: collected.pages_fetched,
            observed_at: collected.last_observed_at,
        },
        confirmed_cancels: aggregated.confirmed_cancels,
    }))
}

async fn parse_all_order_entries(
    transport: &KbTransport,
    scope: &Scope,
    pages: &[Vec<Map<String, Value>>],
    currency: &Currency,
    deadline: Deadline,
) -> Result<Vec<ParsedKbOrderEntry>, String> {
    let mut symbol_cache = transport.symbol_map.clone();
    let mut seen_order_nos = BTreeSet::new();
    let mut entries = Vec::new();
    for page in pages {
        for row in page {
            let Some(entry) = parse_order_row(
                transport,
                scope.mode,
                scope.market,
                row,
                currency,
                &mut symbol_cache,
                deadline,
            )
            .await?
            else {
                continue;
            };
            if !seen_order_nos.insert(entry.row.order_id.clone()) {
                return Err("kb_orders_duplicate_order_no".to_owned());
            }
            entries.push(entry);
        }
    }
    Ok(entries)
}

async fn parse_order_row(
    transport: &KbTransport,
    mode: Mode,
    market: Market,
    row: &Map<String, Value>,
    currency: &Currency,
    symbol_cache: &mut BTreeMap<String, String>,
    deadline: Deadline,
) -> Result<Option<ParsedKbOrderEntry>, String> {
    match market {
        Market::Kr => parse_kr_order_row(transport, mode, row, currency, symbol_cache, deadline)
            .await
            .map(Some),
        Market::Us => {
            parse_us_order_row(transport, mode, row, currency, symbol_cache, deadline).await
        }
        Market::Crypto => Err("unsupported_market".to_owned()),
    }
}

async fn parse_kr_order_row(
    transport: &KbTransport,
    mode: Mode,
    row: &Map<String, Value>,
    krw: &Currency,
    symbol_cache: &mut BTreeMap<String, String>,
    deadline: Deadline,
) -> Result<ParsedKbOrderEntry, String> {
    let symbol = resolve_kb_response_symbol(
        transport,
        mode,
        row.get("stnd_is_no").and_then(Value::as_str),
        Market::Kr,
        symbol_cache,
        deadline,
    )
    .await?;
    let order_id = extract_valid_order_no(row)?;
    let quantity = parse_nonneg_whole(row.get("ordr_q"), "kb_ssqm2341_invalid_ordr_q")?;
    let filled = parse_nonneg_whole(row.get("tl_ccls_q"), "kb_ssqm2341_invalid_tl_ccls_q")?;
    let remaining = parse_nonneg_whole(row.get("nccls_q"), "kb_ssqm2341_invalid_nccls_q")?;
    let rejected_marker = has_kr_rejection_marker(row)?;
    let status = classify_kb_quantity_status(quantity, filled, 0, remaining, rejected_marker)?;
    let confirmed_cancel =
        extract_kr_confirmed_cancel(row, &order_id, &symbol, quantity, filled, remaining)?;
    let price = parse_optional_price(row.get("ordr_uprc"), "kb_ssqm2341_invalid_ordr_uprc")?
        .map(|d| decimal_to_price(d, krw.clone(), "kb_ssqm2341_price"))
        .transpose()?;
    let fill_price = if filled == 1 {
        parse_optional_price(row.get("ccls_uprc"), "kb_ssqm2341_invalid_ccls_uprc")?
            .map(|d| decimal_to_price(d, krw.clone(), "kb_ssqm2341_fill_price"))
            .transpose()?
    } else {
        None
    };
    Ok(ParsedKbOrderEntry {
        row: KbOrderRow {
            order_id,
            symbol,
            market: Market::Kr,
            side: None,
            quantity: u64_to_qty(quantity, "kb_ssqm2341_qty")?,
            filled: u64_to_qty(filled, "kb_ssqm2341_filled")?,
            confirmed_cancelled: u64_to_qty(0, "kb_ssqm2341_cancelled")?,
            remaining: u64_to_qty(remaining, "kb_ssqm2341_remaining")?,
            price,
            fill_price,
            status,
        },
        quantity_u64: quantity,
        filled_u64: filled,
        remaining_u64: remaining,
        rejected_marker,
        confirmed_cancel,
    })
}

async fn parse_us_order_row(
    transport: &KbTransport,
    mode: Mode,
    row: &Map<String, Value>,
    usd: &Currency,
    symbol_cache: &mut BTreeMap<String, String>,
    deadline: Deadline,
) -> Result<Option<ParsedKbOrderEntry>, String> {
    let text = |key: &str| {
        row.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    // Only a row that names another currency may be skipped; anything else could hide an order.
    if text("crncy_cd").ok_or_else(|| "kb_spqm2204_missing_crncy_cd".to_owned())? != "USD" {
        return Ok(None);
    }
    let venue_code = text("frex_ccd").ok_or_else(|| "kb_spqm2204_missing_frex_ccd".to_owned())?;
    if KbUsVenue::parse_kb_code(venue_code).is_none() {
        return Err("kb_spqm2204_unknown_frex_ccd".to_owned());
    }
    let symbol = resolve_kb_response_symbol(
        transport,
        mode,
        row.get("shrt_is_cd").and_then(Value::as_str),
        Market::Us,
        symbol_cache,
        deadline,
    )
    .await?;
    let order_id = extract_valid_order_no(row)?;
    let quantity = parse_nonneg_whole(row.get("frgn_ordr_q_p6"), "kb_spqm2204_invalid_qty")?;
    let filled = parse_nonneg_whole(row.get("ccls_q_p6"), "kb_spqm2204_invalid_filled")?;
    let remaining = parse_nonneg_whole(row.get("nccls_q_p6"), "kb_spqm2204_invalid_remaining")?;
    let rejected_marker = has_us_rejection_marker(row)?;
    let status = classify_kb_quantity_status(quantity, filled, 0, remaining, rejected_marker)?;
    let confirmed_cancel =
        extract_us_confirmed_cancel(row, &order_id, &symbol, quantity, filled, remaining)?;
    let price = parse_optional_price(row.get("frgn_ordr_prc_p6"), "kb_spqm2204_invalid_price")?
        .map(|d| decimal_to_price(d, usd.clone(), "kb_spqm2204_price"))
        .transpose()?;
    let fill_price = if filled == 1 {
        parse_optional_price(
            row.get("frgn_ccls_prc_p6"),
            "kb_spqm2204_invalid_fill_price",
        )?
        .map(|d| decimal_to_price(d, usd.clone(), "kb_spqm2204_fill_price"))
        .transpose()?
    } else {
        None
    };
    let side = match row.get("etc_trd_ccd").and_then(Value::as_str) {
        Some("01") => Some(OrderSide::Sell),
        Some("02") => Some(OrderSide::Buy),
        _ => None,
    };
    Ok(Some(ParsedKbOrderEntry {
        row: KbOrderRow {
            order_id,
            symbol,
            market: Market::Us,
            side,
            quantity: u64_to_qty(quantity, "kb_spqm2204_qty")?,
            filled: u64_to_qty(filled, "kb_spqm2204_filled")?,
            confirmed_cancelled: u64_to_qty(0, "kb_spqm2204_cancelled")?,
            remaining: u64_to_qty(remaining, "kb_spqm2204_remaining")?,
            price,
            fill_price,
            status,
        },
        quantity_u64: quantity,
        filled_u64: filled,
        remaining_u64: remaining,
        rejected_marker,
        confirmed_cancel,
    }))
}

pub(crate) fn extract_valid_order_no(row: &Map<String, Value>) -> Result<String, String> {
    let raw = row
        .get("ordr_no")
        .and_then(Value::as_str)
        .ok_or_else(|| "kb_invalid_ordr_no".to_owned())?;
    if !is_valid_kb_order_no(raw) {
        return Err("kb_invalid_ordr_no".to_owned());
    }
    Ok(raw.to_owned())
}
