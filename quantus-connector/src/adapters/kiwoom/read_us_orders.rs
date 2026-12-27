//! Kiwoom read-only US open orders (`ust21050`) and shared US order-row parser (`ust21050`/`ust21150`).
use std::collections::BTreeSet;

use qb_types::{
    time::{Clock, Deadline},
    Currency, Observed,
};
use serde_json::{json, Map, Value};

use crate::{
    adapters::kiwoom::{
        env::{resolve_us_venue, KiwoomUsVenue},
        http::KiwoomTransport,
        parse::{
            is_valid_us_order_no, is_valid_us_symbol, parse_optional_signed_price,
            parse_whole_u64_field, required_str, u64_to_qty,
        },
        types::{
            KiwoomOpenOrdersSnapshot, KiwoomOrderLifecycleStatus, KiwoomOrderRow, KiwoomOrderType,
        },
    },
    core::{ConnectorError, Market, Venue},
    order::OrderSide,
};

const US_ACNT_PATH: &str = "/api/us/acnt";

pub(crate) async fn fetch_us_open_orders<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KiwoomOpenOrdersSnapshot>, ConnectorError> {
    let venue = resolve_us_venue(transport.us_venue, None)?;
    fetch_us_open_orders_for_venue(transport, venue, symbol, clock, deadline).await
}

pub(crate) async fn fetch_us_open_orders_for_venue<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    venue: KiwoomUsVenue,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KiwoomOpenOrdersSnapshot>, ConnectorError> {
    let filter = match symbol {
        Some(sym) if is_valid_us_symbol(sym) => sym,
        Some(_) => return Err(ConnectorError::unsupported("invalid_us_stock_symbol")),
        None => "",
    };
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    if let Err(reason) = transport.check_token_valid(now) {
        return Ok(Observed::Unknown {
            reason: reason.to_owned(),
        });
    }
    let body = json!({
        "stex_tp": venue.as_stex_tp(),
        "stk_cd": filter,
        "ord_dt": "",
        "slby_tp": "0",
    });
    let collected = match transport
        .collect_list_rows(
            US_ACNT_PATH,
            "ust21050",
            &body,
            "result_list",
            clock,
            deadline,
        )
        .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let usd = Currency::new("USD").map_err(|_| ConnectorError::invalid_config("invalid_usd"))?;
    let mut seen = BTreeSet::new();
    let mut orders = Vec::new();
    for raw in &collected.items {
        let Some(obj) = raw.as_object() else {
            return Ok(Observed::Unknown {
                reason: "kiwoom_us_open_order_non_object_row".to_owned(),
            });
        };
        let (Some(kind), Some(listed)) = (
            obj.get("ord_cntr_tp").and_then(Value::as_str),
            obj.get("stk_cd").and_then(Value::as_str),
        ) else {
            return Ok(Observed::Unknown {
                reason: "kiwoom_us_open_order_missing_kind_or_symbol".to_owned(),
            });
        };
        if kind != "10" || (!filter.is_empty() && listed != filter) {
            continue;
        }
        match parse_us_order_row(obj, &usd) {
            Ok((row, _, _, _)) if seen.insert(row.order_id.clone()) => orders.push(row),
            Ok(_) => {
                return Ok(Observed::Unknown {
                    reason: "kiwoom_us_open_order_duplicate_row".to_owned(),
                });
            }
            Err(reason) => return Ok(Observed::Unknown { reason }),
        }
    }
    Ok(Observed::Known(KiwoomOpenOrdersSnapshot {
        provider: Venue::Kiwoom,
        market: Market::Us,
        orders,
        pages_fetched: collected.pages_fetched,
        observed_at: collected.last_observed_at,
    }))
}

/// Parses a Kiwoom US order row (`ust21050` / `ust21150`) with strict USD and conservation checks.
pub(crate) fn parse_us_order_row(
    obj: &Map<String, Value>,
    usd: &Currency,
) -> Result<(KiwoomOrderRow, u64, u64, u64), String> {
    if obj.get("crnc_code").and_then(Value::as_str) != Some("USD") {
        return Err("kiwoom_us_order_non_usd".to_owned());
    }
    let ord_no = required_str(obj.get("ord_no"), "ord_no")?;
    if !is_valid_us_order_no(ord_no) {
        return Err("kiwoom_us_order_invalid_ord_no".to_owned());
    }
    let stk_cd = required_str(obj.get("stk_cd"), "stk_cd")?;
    if !is_valid_us_symbol(stk_cd) {
        return Err("kiwoom_us_order_invalid_stk_cd".to_owned());
    }
    let quantity = parse_whole_u64_field(obj.get("ord_qty"), "ord_qty")?;
    let filled = parse_whole_u64_field(obj.get("cntr_qty"), "cntr_qty")?;
    let remaining = parse_whole_u64_field(obj.get("ord_remnq"), "ord_remnq")?;
    let mdfy_qty = parse_whole_u64_field(obj.get("mdfy_qty"), "mdfy_qty")?;
    let cncl_qty = parse_whole_u64_field(obj.get("cncl_qty"), "cncl_qty")?;
    let changed = mdfy_qty > 0 || cncl_qty > 0;
    let status = if !changed && quantity > 0 && filled.checked_add(remaining) == Some(quantity) {
        if filled > 0 && remaining == 0 {
            KiwoomOrderLifecycleStatus::Filled
        } else if remaining > 0 {
            if filled > 0 {
                KiwoomOrderLifecycleStatus::Partial
            } else {
                KiwoomOrderLifecycleStatus::Open
            }
        } else {
            KiwoomOrderLifecycleStatus::Unknown
        }
    } else {
        KiwoomOrderLifecycleStatus::Unknown
    };
    let side = obj
        .get("slby_tp")
        .and_then(Value::as_str)
        .and_then(|s| match s {
            "1" => Some(OrderSide::Sell),
            "2" => Some(OrderSide::Buy),
            _ => None,
        });
    let order_type = obj
        .get("frgn_trde_tp")
        .and_then(Value::as_str)
        .and_then(|s| match s {
            "00" | "지정가" => Some(KiwoomOrderType::Limit),
            "03" => Some(KiwoomOrderType::Market),
            _ => None,
        });
    let price = parse_optional_signed_price(obj.get("ord_uv"), usd, "ord_uv")?;
    let fill_price = if filled == 1 {
        parse_optional_signed_price(obj.get("cntr_uv"), usd, "cntr_uv")?
    } else {
        None
    };
    let row = KiwoomOrderRow {
        order_id: ord_no.to_owned(),
        symbol: stk_cd.to_owned(),
        market: Market::Us,
        side,
        order_type,
        price,
        quantity: u64_to_qty(quantity, "ord_qty")?,
        filled: u64_to_qty(filled, "cntr_qty")?,
        cancelled: u64_to_qty(0, "cancelled")?,
        remaining: u64_to_qty(remaining, "ord_remnq")?,
        fill_price,
        status,
    };
    Ok((row, quantity, filled, remaining))
}
