//! Read-only KB holdings (`SSQM2952` KR / `SPQM2226` US) and sellable quantity (`SSQM1801`).
use std::collections::BTreeMap;

use qb_types::{
    time::{Clock, Deadline},
    Currency, Observed,
};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::kb::{
        env::normalize_kb_symbol,
        http::{extract_checked_rows, KbPageSpec, KbTransport},
        kr_holdings::parse_ssqm2952_kr_holdings,
        parse::{
            currency_for_kb_market, decimal_to_money, decimal_to_price, parse_nonneg_decimal,
            parse_nonneg_whole, u64_to_qty, verify_spqm2226_empty_foreign_holdings,
            verify_ssqm2952_kr_quantities,
        },
        read_extra::resolve_kb_response_symbol,
        types::{
            KbPageRows, KbPosition, KbPositionsSnapshot, KB_KR_SELLABLE_ROW_KEY, KB_US_ROW_KEY,
        },
    },
    core::{ConnectorError, Market, Mode, Scope},
};

/// Queries KB KR (`SSQM2952`) or US (`SPQM2226`) holdings with all fail-closed guards.
pub(crate) async fn fetch_kb_positions<C: Clock + ?Sized>(
    transport: &KbTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KbPositionsSnapshot>, ConnectorError> {
    transport.validate_read_scope(scope)?;
    match scope.market {
        Market::Kr => fetch_kr_positions(transport, scope.mode, clock, deadline).await,
        Market::Us => fetch_us_positions(transport, scope.mode, clock, deadline).await,
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

async fn fetch_kr_positions<C: Clock + ?Sized>(
    transport: &KbTransport,
    mode: Mode,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KbPositionsSnapshot>, ConnectorError> {
    let (rows, complete) = match fetch_kr_ssqm2952_snapshot(transport, mode, deadline).await {
        Ok(pair) => pair,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    if !complete {
        return Ok(Observed::Unknown {
            reason: "kb_kr_holdings_truncated".to_owned(),
        });
    }
    let positions = match kr_positions_from_rows(transport, &rows) {
        Ok(positions) => positions,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    Ok(Observed::Known(KbPositionsSnapshot {
        market: Market::Kr,
        positions,
        pages_fetched: 1,
        observed_at,
    }))
}

/// Default: every nonzero KR quantity is unknown. Opted in: rows must prove their own quantity.
fn kr_positions_from_rows(
    transport: &KbTransport,
    rows: &[Map<String, Value>],
) -> Result<Vec<KbPosition>, String> {
    if transport.kr_holdings_by_identity {
        return parse_ssqm2952_kr_holdings(rows);
    }
    verify_ssqm2952_kr_quantities(rows).map(|()| Vec::new())
}

async fn fetch_kr_ssqm2952_snapshot(
    transport: &KbTransport,
    mode: Mode,
    deadline: Deadline,
) -> Result<(Vec<Map<String, Value>>, bool), String> {
    let mut body = Map::new();
    body.insert("excg_mktpr_ccd".to_owned(), Value::String("K".to_owned()));
    let data = transport
        .post_read_tr(mode, "ssqm2952", &body, deadline)
        .await?;
    let rows = extract_checked_rows(&data, "Record1", "grid_cnt1")?;
    let total = parse_nonneg_whole(data.get("tl_data_cnt"), "kb_ssqm2952_invalid_tl_data_cnt")?;
    let actual = u64::try_from(rows.len()).map_err(|_| "kb_row_count_overflow".to_owned())?;
    Ok((rows, total == actual))
}

async fn fetch_us_positions<C: Clock + ?Sized>(
    transport: &KbTransport,
    mode: Mode,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KbPositionsSnapshot>, ConnectorError> {
    let mut base_body = Map::new();
    base_body.insert("std_crncy_f".to_owned(), Value::String("1".to_owned()));
    let spec = KbPageSpec {
        tr: "spqm2226",
        base_body: &base_body,
        block_key: "Record2",
        count_key: "grid_cnt2",
    };
    let collected = match transport
        .collect_kb_pages(
            mode,
            spec,
            verify_spqm2226_empty_foreign_holdings,
            clock,
            deadline,
        )
        .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let usd = currency_for_kb_market(Market::Us).map_err(ConnectorError::invalid_config)?;
    let mut page_rows = KbPageRows::new(KB_US_ROW_KEY, "kb_us_positions_page_row_conflict");
    let mut symbol_cache = transport.symbol_map.clone();
    let mut positions = Vec::new();
    for page in &collected.items {
        let fresh = match page_rows.add_page(page) {
            Ok(rows) => rows,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        };
        for row in fresh {
            match parse_us_position_row(transport, mode, row, &usd, &mut symbol_cache, deadline)
                .await
            {
                Ok(Some(pos)) => positions.push(pos),
                Ok(None) => {}
                Err(reason) => return Ok(Observed::Unknown { reason }),
            }
        }
    }
    Ok(Observed::Known(KbPositionsSnapshot {
        market: Market::Us,
        positions,
        pages_fetched: collected.pages_fetched,
        observed_at: collected.last_observed_at,
    }))
}

async fn parse_us_position_row(
    transport: &KbTransport,
    mode: Mode,
    row: &Map<String, Value>,
    usd: &Currency,
    symbol_cache: &mut BTreeMap<String, String>,
    deadline: Deadline,
) -> Result<Option<KbPosition>, String> {
    let ccy = row
        .get("crncy_clsf_nm")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if ccy != "USD" {
        let qty = parse_nonneg_decimal(row.get("frgn_hld_q_p6"), "kb_us_pos_invalid_qty")?;
        if qty > Decimal::ZERO {
            return Err("kb_us_holding_non_usd_currency".to_owned());
        }
        return Ok(None);
    }
    let quantity = parse_nonneg_whole(row.get("frgn_hld_q_p6"), "kb_us_pos_invalid_qty")?;
    if quantity == 0 {
        return Ok(None);
    }
    let sellable = parse_nonneg_whole(
        row.get("frgn_ordr_psbl_q_p6"),
        "kb_us_pos_invalid_sellable_qty",
    )?;
    if sellable > quantity {
        return Err("kb_us_pos_sellable_exceeds_quantity".to_owned());
    }
    let last = parse_nonneg_decimal(row.get("now_prc_p4"), "kb_us_pos_invalid_now_prc")?;
    let avg = parse_nonneg_decimal(row.get("byng_avr_prc_p4"), "kb_us_pos_invalid_avg_prc")?;
    let market_val = last
        .checked_mul(Decimal::from(quantity))
        .ok_or_else(|| "kb_us_pos_market_value_overflow".to_owned())?;
    let symbol = resolve_kb_response_symbol(
        transport,
        mode,
        row.get("is_cd").and_then(Value::as_str),
        Market::Us,
        symbol_cache,
        deadline,
    )
    .await?;
    let name = row
        .get("is_nm")
        .and_then(Value::as_str)
        .ok_or_else(|| "kb_us_pos_missing_name".to_owned())?
        .to_owned();
    Ok(Some(KbPosition {
        symbol,
        name,
        market: Market::Us,
        quantity: u64_to_qty(quantity, "kb_us_pos_qty")?,
        sellable: u64_to_qty(sellable, "kb_us_pos_sellable")?,
        average_price: decimal_to_price(avg, usd.clone(), "kb_us_pos_avg_price")?,
        last_price: decimal_to_price(last, usd.clone(), "kb_us_pos_last_price")?,
        market_value: decimal_to_money(market_val, usd.clone(), "kb_us_pos_market_value")?,
    }))
}

/// Queries sellable quantity for one symbol:
/// - KR: `SSQM2952` when complete (enforcing quantity guard); when truncated, reads paginated
///   `SSQM1801` deduplicated by `KB_KR_SELLABLE_ROW_KEY`.
/// - US: sums `sellable` across verified `SPQM2226` positions.
pub(crate) async fn fetch_kb_sellable_quantity<C: Clock + ?Sized>(
    transport: &KbTransport,
    scope: &Scope,
    symbol: &str,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Decimal>, ConnectorError> {
    transport.validate_read_scope(scope)?;
    let code = normalize_kb_symbol(scope.market, symbol)
        .ok_or_else(|| ConnectorError::unsupported("kb_invalid_symbol"))?;
    if scope.market == Market::Us {
        return sum_us_sellable(transport, scope.mode, &code, clock, deadline).await;
    }
    let (rows, complete) = match fetch_kr_ssqm2952_snapshot(transport, scope.mode, deadline).await {
        Ok(pair) => pair,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    if complete {
        return match kr_positions_from_rows(transport, &rows) {
            Ok(held) => Ok(sum_sellable(&held, &code)),
            Err(reason) => Ok(Observed::Unknown { reason }),
        };
    }
    fetch_kr_sellable_via_ssqm1801(transport, scope.mode, &code, clock, deadline).await
}

async fn sum_us_sellable<C: Clock + ?Sized>(
    transport: &KbTransport,
    mode: Mode,
    code: &str,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Decimal>, ConnectorError> {
    let snap = match fetch_us_positions(transport, mode, clock, deadline).await? {
        Observed::Known(s) => s,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    Ok(sum_sellable(&snap.positions, code))
}

fn sum_sellable(positions: &[KbPosition], code: &str) -> Observed<Decimal> {
    let mut total = Decimal::ZERO;
    for pos in positions.iter().filter(|p| p.symbol == code) {
        match parse_nonneg_decimal(
            Some(&Value::String(pos.sellable.value())),
            "kb_sellable_invalid_qty",
        ) {
            Ok(qty) => total += qty,
            Err(reason) => return Observed::Unknown { reason },
        }
    }
    Observed::Known(total)
}

async fn fetch_kr_sellable_via_ssqm1801<C: Clock + ?Sized>(
    transport: &KbTransport,
    mode: Mode,
    target_code: &str,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Decimal>, ConnectorError> {
    let mut base_body = Map::new();
    base_body.insert("mkt_tm_ccd".to_owned(), Value::String("1".to_owned()));
    base_body.insert("inq_clsf".to_owned(), Value::String("0".to_owned()));
    base_body.insert("is_no".to_owned(), Value::String(String::new()));
    let spec = KbPageSpec {
        tr: "ssqm1801",
        base_body: &base_body,
        block_key: "Record1",
        count_key: "grid_cnt1",
    };
    let collected = match transport
        .collect_kb_pages(mode, spec, |_| Ok(()), clock, deadline)
        .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let mut page_rows = KbPageRows::new(KB_KR_SELLABLE_ROW_KEY, "kb_kr_sellable_page_row_conflict");
    let mut symbol_cache = transport.symbol_map.clone();
    let mut total: u64 = 0;
    for page in &collected.items {
        let fresh = match page_rows.add_page(page) {
            Ok(rows) => rows,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        };
        for row in fresh {
            let sym = match resolve_kb_response_symbol(
                transport,
                mode,
                row.get("is_no").and_then(Value::as_str),
                Market::Kr,
                &mut symbol_cache,
                deadline,
            )
            .await
            {
                Ok(s) => s,
                Err(reason) => return Ok(Observed::Unknown { reason }),
            };
            if sym == target_code {
                let qty = match parse_nonneg_whole(
                    row.get("ordr_psbl_q"),
                    "kb_ssqm1801_invalid_ordr_psbl_q",
                ) {
                    Ok(q) => q,
                    Err(reason) => return Ok(Observed::Unknown { reason }),
                };
                total = match total.checked_add(qty) {
                    Some(sum) => sum,
                    None => {
                        return Ok(Observed::Unknown {
                            reason: "kb_ssqm1801_sellable_overflow".to_owned(),
                        });
                    }
                };
            }
        }
    }
    Ok(Observed::Known(Decimal::from(total)))
}
