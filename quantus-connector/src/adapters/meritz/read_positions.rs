//! Read-only Meritz KR/US equity holdings (with KR open-sell deduction) and order lists.
use std::collections::BTreeMap;

use qb_types::{
    time::{Clock, Deadline},
    Currency, Observed,
};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::meritz::{
        env::validate_meritz_read_scope,
        http::MeritzTransport,
        parse::{
            classify_us_overseas_row, currency_for_market, decimal_to_money, decimal_to_price,
            decimal_to_qty, is_valid_us_symbol, normalize_input_symbol, normalize_kr_symbol,
            parse_non_negative_decimal, parse_whole_u64, OverseasRowScope,
        },
        read_orders::{fetch_kr_order_evals, fetch_us_order_evals},
        types::{
            MeritzOrderLifecycleStatus, MeritzOrdersSnapshot, MeritzPosition,
            MeritzPositionsSnapshot,
        },
    },
    core::{ConnectorError, Market, Scope},
    order::OrderSide,
};

const KR_HOLDINGS_KEYS: &[&str] = &[
    "iscd",
    "mksc_cls_name",
    "loan_date",
    "loan_mtrt_date",
    "loan_dtl_type_code",
];
const US_HOLDINGS_KEYS: &[&str] = &[
    "iscd",
    "rmnd_clcd",
    "loan_date",
    "loan_dtl_type_code",
    "mtrt_date",
];

pub(crate) async fn fetch_positions<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<MeritzPositionsSnapshot>, ConnectorError> {
    validate_meritz_read_scope(scope, transport.allow_overseas)?;
    if let Err(reason) = transport.check_bound_account(scope) {
        return Ok(Observed::Unknown { reason });
    }
    match scope.market {
        Market::Kr => fetch_kr_positions(transport, clock, deadline).await,
        Market::Us => fetch_us_positions(transport, clock, deadline).await,
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

async fn fetch_kr_positions<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<MeritzPositionsSnapshot>, ConnectorError> {
    let params = [("nthn_rmnd_incu_yn", "N".to_owned())];
    let paged = match transport
        .collect_paged_rows(
            "/accounts/v1/me/holdings",
            &params,
            Some(KR_HOLDINGS_KEYS),
            clock,
            deadline,
        )
        .await
    {
        Observed::Known(p) => p,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let orders = match fetch_kr_order_evals(transport, None, clock, deadline).await? {
        Observed::Known(list) => list,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let mut committed: BTreeMap<String, Decimal> = BTreeMap::new();
    for entry in &orders.orders {
        // An order whose side is not reported may be a sell, so it is reserved too.
        let active_sell = entry.row.side != Some(OrderSide::Buy)
            && matches!(
                entry.row.status,
                MeritzOrderLifecycleStatus::Open
                    | MeritzOrderLifecycleStatus::Partial
                    | MeritzOrderLifecycleStatus::Unknown
            );
        if active_sell {
            let reserve = entry.remaining.unwrap_or(entry.quantity);
            let slot = committed
                .entry(entry.row.symbol.clone())
                .or_insert(Decimal::ZERO);
            let Some(next) = slot.checked_add(reserve) else {
                return Ok(Observed::Unknown {
                    reason: "meritz_kr_committed_qty_overflow".to_owned(),
                });
            };
            *slot = next;
        }
    }
    let krw = currency_for_market(Market::Kr).map_err(ConnectorError::invalid_config)?;
    let mut positions = Vec::new();
    for row in &paged.rows {
        match (
            row.get("pros_trgt_cls_code").and_then(Value::as_str),
            row.get("mksc_cls_name").and_then(Value::as_str),
        ) {
            (Some("1"), Some("주식일반")) => {}
            (Some("J"), _) | (Some("1"), Some(_)) => continue,
            _ => {
                return Ok(Observed::Unknown {
                    reason: "meritz_kr_holding_unclassified_row".to_owned(),
                });
            }
        }
        match parse_kr_position_row(row, &committed, &krw) {
            Ok(pos) => positions.push(pos),
            Err(reason) => return Ok(Observed::Unknown { reason }),
        }
    }
    Ok(Observed::Known(MeritzPositionsSnapshot {
        market: Market::Kr,
        positions,
        pages_fetched: paged.pages_fetched,
        observed_at: paged.last_observed_at,
    }))
}

fn parse_kr_position_row(
    row: &Map<String, Value>,
    committed: &BTreeMap<String, Decimal>,
    krw: &Currency,
) -> Result<MeritzPosition, String> {
    let symbol = row
        .get("iscd")
        .and_then(Value::as_str)
        .and_then(normalize_kr_symbol)
        .ok_or_else(|| "meritz_kr_holding_invalid_iscd".to_owned())?;
    let name = row
        .get("isnm")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let held = Decimal::from(parse_whole_u64(row.get("rmnd_qty"), "rmnd_qty")?);
    let reserved = committed.get(&symbol).copied().unwrap_or(Decimal::ZERO);
    let sellable = (held - reserved).max(Decimal::ZERO);
    let avg_dec = parse_non_negative_decimal(row.get("byng_unpr"), "byng_unpr")?;
    let last_dec = parse_non_negative_decimal(row.get("psnt_prc"), "psnt_prc")?;
    let val_dec = parse_non_negative_decimal(row.get("vltn_amt"), "vltn_amt")?;
    Ok(MeritzPosition {
        symbol,
        name,
        market: Market::Kr,
        quantity: decimal_to_qty(held, "rmnd_qty")?,
        sellable: decimal_to_qty(sellable, "sellable")?,
        average_price: decimal_to_price(avg_dec, krw, "byng_unpr")?,
        last_price: decimal_to_price(last_dec, krw, "psnt_prc")?,
        market_value: decimal_to_money(val_dec, krw, "vltn_amt")?,
    })
}

async fn fetch_us_positions<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<MeritzPositionsSnapshot>, ConnectorError> {
    let paged = match transport
        .collect_paged_rows(
            "/accounts/v1/me/overseas/holdings",
            &[],
            Some(US_HOLDINGS_KEYS),
            clock,
            deadline,
        )
        .await
    {
        Observed::Known(p) => p,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let usd = currency_for_market(Market::Us).map_err(ConnectorError::invalid_config)?;
    let mut positions = Vec::new();
    for row in &paged.rows {
        match classify_us_overseas_row(row) {
            Ok(OverseasRowScope::UsUsd) => {}
            Ok(OverseasRowScope::NonUs) => continue,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        }
        match row.get("rmnd_clcd").and_then(Value::as_str) {
            Some("1" | "2") => {}
            Some("3") => continue,
            _ => {
                return Ok(Observed::Unknown {
                    reason: "meritz_us_holding_unclassified_row".to_owned(),
                });
            }
        }
        match parse_us_position_row(row, &usd) {
            Ok(pos) => positions.push(pos),
            Err(reason) => return Ok(Observed::Unknown { reason }),
        }
    }
    Ok(Observed::Known(MeritzPositionsSnapshot {
        market: Market::Us,
        positions,
        pages_fetched: paged.pages_fetched,
        observed_at: paged.last_observed_at,
    }))
}

fn parse_us_position_row(
    row: &Map<String, Value>,
    usd: &Currency,
) -> Result<MeritzPosition, String> {
    let symbol = row
        .get("ovrs_stck_symb_iscd")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| is_valid_us_symbol(s))
        .ok_or_else(|| "meritz_us_holding_invalid_symbol".to_owned())?
        .to_owned();
    if let Some(raw_iscd) = row.get("iscd").and_then(Value::as_str).map(str::trim) {
        let base = match raw_iscd.rsplit_once('.') {
            Some((head, tail)) if tail.len() >= 2 => head,
            Some(_) | None => raw_iscd,
        };
        if !base.is_empty() && base != symbol {
            return Err("meritz_us_holding_symbol_mismatch".to_owned());
        }
    }
    let name = row
        .get("isnm")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let held = parse_non_negative_decimal(row.get("rmnd_dqty"), "rmnd_dqty")?;
    let able = parse_non_negative_decimal(row.get("seln_able_dqty"), "seln_able_dqty")?;
    let sellable = able.min(held);
    let avg_dec = parse_non_negative_decimal(row.get("avrg_unpr"), "avrg_unpr")?;
    let last_dec = parse_non_negative_decimal(row.get("psnt_prc"), "psnt_prc")?;
    let val_dec = parse_non_negative_decimal(row.get("frcr_vltn_amt"), "frcr_vltn_amt")?;
    Ok(MeritzPosition {
        symbol,
        name,
        market: Market::Us,
        quantity: decimal_to_qty(held, "rmnd_dqty")?,
        sellable: decimal_to_qty(sellable, "seln_able_dqty")?,
        average_price: decimal_to_price(avg_dec, usd, "avrg_unpr")?,
        last_price: decimal_to_price(last_dec, usd, "psnt_prc")?,
        market_value: decimal_to_money(val_dec, usd, "frcr_vltn_amt")?,
    })
}

pub(crate) async fn fetch_orders<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    scope: &Scope,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<MeritzOrdersSnapshot>, ConnectorError> {
    validate_meritz_read_scope(scope, transport.allow_overseas)?;
    if let Err(reason) = transport.check_bound_account(scope) {
        return Ok(Observed::Unknown { reason });
    }
    let norm_symbol = match symbol {
        Some(raw) => Some(
            normalize_input_symbol(scope.market, raw)
                .ok_or_else(|| ConnectorError::unsupported("meritz_invalid_symbol"))?,
        ),
        None => None,
    };
    let evals = match scope.market {
        Market::Kr => {
            fetch_kr_order_evals(transport, norm_symbol.as_deref(), clock, deadline).await?
        }
        Market::Us => {
            fetch_us_order_evals(transport, norm_symbol.as_deref(), clock, deadline).await?
        }
        Market::Crypto => return Err(ConnectorError::unsupported("unsupported_market")),
    };
    match evals {
        Observed::Known(list) => Ok(Observed::Known(MeritzOrdersSnapshot {
            market: scope.market,
            orders: list.orders.into_iter().map(|e| e.row).collect(),
            pages_fetched: list.pages_fetched,
            observed_at: list.observed_at,
        })),
        Observed::Unknown { reason } => Ok(Observed::Unknown { reason }),
    }
}
