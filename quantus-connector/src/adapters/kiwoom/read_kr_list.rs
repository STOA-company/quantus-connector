//! Kiwoom read-only KR paginated list queries (`kt00018` positions and `ka10075` open orders).
use std::collections::BTreeSet;

use qb_types::{
    time::{Clock, Deadline},
    Currency, Observed, Price,
};
use rust_decimal::Decimal;
use serde_json::{json, Value};

use crate::{
    adapters::kiwoom::{
        http::KiwoomTransport,
        parse::{
            decimal_to_money, decimal_to_price, is_valid_kr_order_no, normalize_kr_input_symbol,
            normalize_kr_symbol, parse_kr_whole_field, parse_non_negative_decimal_str,
            parse_non_negative_signed_price, parse_optional_signed_price, parse_whole_u64_field,
            required_str, u64_to_qty,
        },
        types::{
            KiwoomOpenOrdersSnapshot, KiwoomOrderLifecycleStatus, KiwoomOrderRow, KiwoomOrderType,
            KiwoomPosition, KiwoomPositionQueryType, KiwoomPositionsSnapshot,
        },
    },
    core::{ConnectorError, Market, Venue},
    order::OrderSide,
};

const KR_ACNT_PATH: &str = "/api/dostk/acnt";

pub(crate) async fn fetch_kr_positions<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    query_type: Option<KiwoomPositionQueryType>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KiwoomPositionsSnapshot>, ConnectorError> {
    let Some(qry_tp) = query_type.or(transport.position_query_type) else {
        return Err(ConnectorError::invalid_config(
            "kiwoom_position_query_type_required",
        ));
    };
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    if let Err(reason) = transport.check_token_valid(now) {
        return Ok(Observed::Unknown {
            reason: reason.to_owned(),
        });
    }
    let body = json!({ "dmst_stex_tp": "KRX", "qry_tp": qry_tp.as_wire_str() });
    let collected = match transport
        .collect_list_rows(
            KR_ACNT_PATH,
            "kt00018",
            &body,
            "acnt_evlt_remn_indv_tot",
            clock,
            deadline,
        )
        .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let krw = Currency::new("KRW").map_err(|_| ConnectorError::invalid_config("invalid_krw"))?;
    let mut seen = BTreeSet::new();
    let mut positions = Vec::with_capacity(collected.items.len());
    for raw in &collected.items {
        match parse_kr_position_row(raw, &krw) {
            // The per-lot query may list one symbol several times; the aggregated one may not.
            Ok(pos)
                if qry_tp == KiwoomPositionQueryType::Individual
                    || seen.insert(pos.symbol.clone()) =>
            {
                positions.push(pos);
            }
            Ok(_) => {
                return Ok(Observed::Unknown {
                    reason: "kiwoom_kr_position_duplicate_symbol".to_owned(),
                });
            }
            Err(reason) => return Ok(Observed::Unknown { reason }),
        }
    }
    Ok(Observed::Known(KiwoomPositionsSnapshot {
        provider: Venue::Kiwoom,
        market: Market::Kr,
        positions,
        pages_fetched: collected.pages_fetched,
        observed_at: collected.last_observed_at,
    }))
}

fn parse_kr_position_row(raw: &Value, krw: &Currency) -> Result<KiwoomPosition, String> {
    let obj = raw
        .as_object()
        .ok_or_else(|| "kiwoom_kr_position_non_object_row".to_owned())?;
    let stk_cd = required_str(obj.get("stk_cd"), "stk_cd")?;
    let symbol = normalize_kr_symbol(stk_cd)
        .ok_or_else(|| "kiwoom_kr_position_invalid_stk_cd".to_owned())?;
    let name = required_str(obj.get("stk_nm"), "stk_nm")?.to_owned();
    let qty_u64 = parse_kr_whole_field(obj.get("rmnd_qty"), "rmnd_qty")?;
    let sellable_u64 = parse_kr_whole_field(obj.get("trde_able_qty"), "trde_able_qty")?;
    if sellable_u64 > qty_u64 {
        return Err("kiwoom_kr_sellable_exceeds_quantity".to_owned());
    }
    let average_price = parse_non_negative_signed_price(obj.get("pur_pric"), krw, "pur_pric")?;
    let last_price = parse_non_negative_signed_price(obj.get("cur_prc"), krw, "cur_prc")?;
    let evlt_dec = Decimal::from(parse_kr_whole_field(obj.get("evlt_amt"), "evlt_amt")?);
    Ok(KiwoomPosition {
        symbol,
        name,
        market: Market::Kr,
        quantity: u64_to_qty(qty_u64, "rmnd_qty")?,
        sellable: u64_to_qty(sellable_u64, "trde_able_qty")?,
        average_price,
        last_price,
        market_value: decimal_to_money(evlt_dec, krw, "evlt_amt")?,
    })
}

pub(crate) async fn fetch_kr_open_orders<C: Clock + ?Sized>(
    transport: &KiwoomTransport,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KiwoomOpenOrdersSnapshot>, ConnectorError> {
    let filter_code = match symbol {
        Some(raw) => match normalize_kr_input_symbol(raw) {
            Some(code) => Some(code),
            None => return Err(ConnectorError::unsupported("invalid_kr_stock_symbol")),
        },
        None => None,
    };
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    if let Err(reason) = transport.check_token_valid(now) {
        return Ok(Observed::Unknown {
            reason: reason.to_owned(),
        });
    }
    let body = match &filter_code {
        Some(code) => json!({ "all_stk_tp": "1", "trde_tp": "0", "stex_tp": "1", "stk_cd": code }),
        None => json!({ "all_stk_tp": "0", "trde_tp": "0", "stex_tp": "1" }),
    };
    let collected = match transport
        .collect_list_rows(KR_ACNT_PATH, "ka10075", &body, "oso", clock, deadline)
        .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let krw = Currency::new("KRW").map_err(|_| ConnectorError::invalid_config("invalid_krw"))?;
    let mut seen = BTreeSet::new();
    let mut orders = Vec::new();
    for raw in &collected.items {
        match parse_kr_open_order_row(raw, filter_code.as_deref(), &krw) {
            Ok(Some(order)) if seen.insert(order.order_id.clone()) => orders.push(order),
            Ok(Some(_)) => {
                return Ok(Observed::Unknown {
                    reason: "kiwoom_kr_open_order_duplicate_row".to_owned(),
                });
            }
            Ok(None) => {}
            Err(reason) => return Ok(Observed::Unknown { reason }),
        }
    }
    Ok(Observed::Known(KiwoomOpenOrdersSnapshot {
        provider: Venue::Kiwoom,
        market: Market::Kr,
        orders,
        pages_fetched: collected.pages_fetched,
        observed_at: collected.last_observed_at,
    }))
}

fn parse_kr_open_order_row(
    raw: &Value,
    filter_code: Option<&str>,
    krw: &Currency,
) -> Result<Option<KiwoomOrderRow>, String> {
    let obj = raw
        .as_object()
        .ok_or_else(|| "kiwoom_kr_open_order_non_object_row".to_owned())?;
    let stk_cd = required_str(obj.get("stk_cd"), "stk_cd")?;
    let listed = normalize_kr_symbol(stk_cd)
        .ok_or_else(|| "kiwoom_kr_open_order_invalid_stk_cd".to_owned())?;
    if filter_code.is_some_and(|want| listed != want) {
        return Ok(None);
    }
    let ord_no = required_str(obj.get("ord_no"), "ord_no")?;
    if !is_valid_kr_order_no(ord_no) {
        return Err("kiwoom_kr_open_order_invalid_ord_no".to_owned());
    }
    let quantity = parse_whole_u64_field(obj.get("ord_qty"), "ord_qty")?;
    let filled = parse_whole_u64_field(obj.get("cntr_qty"), "cntr_qty")?;
    let remaining = parse_whole_u64_field(obj.get("oso_qty"), "oso_qty")?;
    let price = parse_optional_signed_price(obj.get("ord_pric"), krw, "ord_pric")?;
    let fill_price = parse_kr_average_fill(obj.get("cntr_tot_amt"), filled, krw)?;
    let side = obj.get("io_tp_nm").and_then(Value::as_str).and_then(|s| {
        match s.trim().trim_start_matches(['+', '-']) {
            "매수" => Some(OrderSide::Buy),
            "매도" => Some(OrderSide::Sell),
            _ => None,
        }
    });
    let order_type = obj
        .get("trde_tp")
        .and_then(Value::as_str)
        .and_then(|s| match s.trim() {
            "보통" | "지정가" => Some(KiwoomOrderType::Limit),
            "시장가" => Some(KiwoomOrderType::Market),
            _ => None,
        });
    let exceeds_quantity = filled
        .checked_add(remaining)
        .is_none_or(|accounted| accounted > quantity);
    let status = if remaining > 0 && !exceeds_quantity {
        if filled > 0 {
            KiwoomOrderLifecycleStatus::Partial
        } else {
            KiwoomOrderLifecycleStatus::Open
        }
    } else {
        KiwoomOrderLifecycleStatus::Unknown
    };
    Ok(Some(KiwoomOrderRow {
        order_id: ord_no.to_owned(),
        symbol: listed,
        market: Market::Kr,
        side,
        order_type,
        price,
        quantity: u64_to_qty(quantity, "ord_qty")?,
        filled: u64_to_qty(filled, "cntr_qty")?,
        cancelled: u64_to_qty(0, "cancelled")?,
        remaining: u64_to_qty(remaining, "oso_qty")?,
        fill_price,
        status,
    }))
}

fn parse_kr_average_fill(
    raw_total: Option<&Value>,
    filled: u64,
    krw: &Currency,
) -> Result<Option<Price>, String> {
    if filled == 0 {
        return Ok(None);
    }
    let Some(val) = raw_total else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let text = val
        .as_str()
        .map(str::trim)
        .ok_or_else(|| "kiwoom_non_string_cntr_tot_amt".to_owned())?;
    if text.is_empty() {
        return Ok(None);
    }
    let total = parse_non_negative_decimal_str(Some(val), "cntr_tot_amt")?;
    if total <= Decimal::ZERO {
        return Ok(None);
    }
    let avg = total
        .checked_div(Decimal::from(filled))
        .ok_or_else(|| "kiwoom_avg_fill_div_overflow".to_owned())?;
    decimal_to_price(avg, krw, "cntr_tot_amt").map(Some)
}
