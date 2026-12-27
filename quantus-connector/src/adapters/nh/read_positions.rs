//! NH read-only paginated KR (`balance` + `sellableQuantity`) and US (`balance`) positions.
use std::collections::{BTreeMap, BTreeSet};

use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use rust_decimal::Decimal;
use serde::Serialize;

use crate::{
    adapters::nh::{
        env::validate_nh_read_scope,
        http::NhTransport,
        json::{NhJson, NhJsonObject},
        read_balance::{kr_balance_input, us_balance_input, KR_BALANCE_PATH, US_BALANCE_PATH},
        read_parse::{
            currency_for_market, decimal_to_money, decimal_to_price, is_valid_us_symbol,
            normalize_kr_symbol, parse_non_negative_decimal, parse_whole_u64, u64_to_qty,
        },
        types::{NhPosition, NhPositionsSnapshot},
    },
    core::{ConnectorError, Market, Scope, Venue},
};

const KR_SELLABLE_PATH: &str = "/krstock/inquiry/v1/sellableQuantity";

#[derive(Serialize)]
struct KrSellableInput<'a> {
    act_no: &'a str,
    iem_cd: &'a str,
    cfd_lon_cd: &'static str,
}

struct KrPositionAccum {
    name: String,
    quantity: u64,
    cost: Decimal,
    last: Decimal,
    value: Decimal,
}

/// Queries paginated NH KR or US equity positions with exact `Decimal` amounts.
pub(crate) async fn positions<C: Clock + ?Sized>(
    transport: &NhTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<NhPositionsSnapshot>, ConnectorError> {
    validate_nh_read_scope(scope, transport.allow_overseas)?;
    if let Err(reason) = transport.check_account_ref(scope) {
        return Ok(Observed::Unknown { reason });
    }
    match scope.market {
        Market::Kr => fetch_kr_positions(transport, clock, deadline).await,
        Market::Us => fetch_us_positions(transport, clock, deadline).await,
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

async fn fetch_kr_positions<C: Clock + ?Sized>(
    transport: &NhTransport,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<NhPositionsSnapshot>, ConnectorError> {
    let collected = match transport
        .collect_paginated_pages(
            false,
            KR_BALANCE_PATH,
            &kr_balance_input(transport),
            clock,
            deadline,
        )
        .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let grouped = match collect_and_group_kr_positions(&collected.items) {
        Ok(map) => map,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let krw = match currency_for_market(Market::Kr) {
        Ok(c) => c,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let mut positions = Vec::with_capacity(grouped.len());
    let mut latest_at = collected.last_observed_at;
    for (symbol, item) in grouped {
        let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let sellable = match fetch_kr_sellable_qty(transport, &symbol, now, deadline).await {
            Ok(qty) => qty,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        };
        latest_at = now;
        let avg_dec = item.cost / Decimal::from(item.quantity);
        let pos = match (
            u64_to_qty(item.quantity, "itg_bnc_qty"),
            u64_to_qty(sellable, "sll_pbl_qty"),
            decimal_to_price(avg_dec, &krw, "phs_pr"),
            decimal_to_price(item.last, &krw, "now_pr"),
            decimal_to_money(item.value, &krw, "eal_amt"),
        ) {
            (
                Ok(quantity),
                Ok(sellable_qty),
                Ok(average_price),
                Ok(last_price),
                Ok(market_value),
            ) => NhPosition {
                symbol,
                name: item.name,
                market: Market::Kr,
                quantity,
                sellable: sellable_qty,
                average_price,
                last_price,
                market_value,
            },
            (Err(r), _, _, _, _)
            | (_, Err(r), _, _, _)
            | (_, _, Err(r), _, _)
            | (_, _, _, Err(r), _)
            | (_, _, _, _, Err(r)) => return Ok(Observed::Unknown { reason: r }),
        };
        positions.push(pos);
    }
    Ok(Observed::Known(NhPositionsSnapshot {
        provider: Venue::Nh,
        market: Market::Kr,
        positions,
        pages_fetched: collected.pages_fetched,
        observed_at: latest_at,
    }))
}

fn collect_and_group_kr_positions(
    pages: &[(NhJsonObject, String)],
) -> Result<BTreeMap<String, KrPositionAccum>, String> {
    let mut rows = Vec::new();
    for (page, rsp_cd) in pages {
        match page.get("Output_1") {
            Some(NhJson::Array(arr)) => rows.extend(arr.iter()),
            None | Some(NhJson::Null) if rsp_cd == "13578" => {}
            _ => return Err("nh_kr_positions_invalid_output_1".to_owned()),
        }
    }
    let Some((last_page, last_code)) = pages.last() else {
        return Err("nh_kr_positions_empty_pages".to_owned());
    };
    let has_summary = last_page.get("Output_0").is_some_and(NhJson::is_object);
    if !has_summary {
        let empty_13578 = last_code == "13578"
            && rows.is_empty()
            && last_page.get("Output_0").is_none_or(NhJson::is_null);
        if !empty_13578 {
            return Err("nh_kr_positions_missing_summary".to_owned());
        }
    }
    let mut grouped: BTreeMap<String, KrPositionAccum> = BTreeMap::new();
    for item in rows {
        let Some(row) = item.as_object() else {
            return Err("nh_kr_position_invalid_row".to_owned());
        };
        let raw_sym = row
            .get("iem_cd")
            .and_then(NhJson::as_str)
            .ok_or_else(|| "nh_kr_position_missing_symbol".to_owned())?;
        let symbol = normalize_kr_symbol(raw_sym)
            .ok_or_else(|| "nh_kr_position_invalid_symbol".to_owned())?;
        let qty = parse_whole_u64(row.get("itg_bnc_qty"), "itg_bnc_qty")?;
        if qty == 0 {
            continue;
        }
        let phs_pr = parse_non_negative_decimal(row.get("phs_pr"), "phs_pr")?;
        let now_pr = parse_non_negative_decimal(row.get("now_pr"), "now_pr")?;
        let eal_amt = parse_non_negative_decimal(row.get("eal_amt"), "eal_amt")?;
        let row_cost = phs_pr
            .checked_mul(Decimal::from(qty))
            .ok_or_else(|| "nh_kr_position_cost_overflow".to_owned())?;
        let name = parse_position_name(row.get("iem_nm"))?;
        if let Some(acc) = grouped.get_mut(&symbol) {
            if acc.last != now_pr {
                return Err("nh_kr_position_price_conflict".to_owned());
            }
            acc.quantity = acc
                .quantity
                .checked_add(qty)
                .ok_or_else(|| "nh_kr_position_qty_overflow".to_owned())?;
            acc.cost = acc
                .cost
                .checked_add(row_cost)
                .ok_or_else(|| "nh_kr_position_cost_overflow".to_owned())?;
            acc.value = acc
                .value
                .checked_add(eal_amt)
                .ok_or_else(|| "nh_kr_position_value_overflow".to_owned())?;
        } else {
            grouped.insert(
                symbol,
                KrPositionAccum {
                    name,
                    quantity: qty,
                    cost: row_cost,
                    last: now_pr,
                    value: eal_amt,
                },
            );
        }
    }
    Ok(grouped)
}

async fn fetch_kr_sellable_qty(
    transport: &NhTransport,
    symbol: &str,
    now: qb_types::time::UtcInstant,
    deadline: Deadline,
) -> Result<u64, String> {
    let input = KrSellableInput {
        act_no: transport.account_no(),
        iem_cd: symbol,
        cfd_lon_cd: "00",
    };
    let (obj, rsp_cd) = transport
        .post_single_read(false, KR_SELLABLE_PATH, &input, now, deadline)
        .await?;
    let Some(row) = obj.get("Output_0").and_then(NhJson::as_object) else {
        if rsp_cd == "13578" && obj.get("Output_0").is_none_or(NhJson::is_null) {
            return Ok(0);
        }
        return Err("nh_kr_sellable_missing_output_0".to_owned());
    };
    let raw_sym = row
        .get("iem_cd")
        .and_then(NhJson::as_str)
        .ok_or_else(|| "nh_kr_sellable_missing_symbol".to_owned())?;
    if normalize_kr_symbol(raw_sym).as_deref() != Some(symbol) {
        return Err("nh_kr_sellable_symbol_mismatch".to_owned());
    }
    parse_whole_u64(row.get("sll_pbl_qty"), "sll_pbl_qty")
}

async fn fetch_us_positions<C: Clock + ?Sized>(
    transport: &NhTransport,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<NhPositionsSnapshot>, ConnectorError> {
    let collected = match transport
        .collect_paginated_pages(
            false,
            US_BALANCE_PATH,
            &us_balance_input(transport),
            clock,
            deadline,
        )
        .await
    {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    match parse_us_positions_pages(&collected.items) {
        Ok(positions) => Ok(Observed::Known(NhPositionsSnapshot {
            provider: Venue::Nh,
            market: Market::Us,
            positions,
            pages_fetched: collected.pages_fetched,
            observed_at: collected.last_observed_at,
        })),
        Err(reason) => Ok(Observed::Unknown { reason }),
    }
}

fn parse_us_positions_pages(pages: &[(NhJsonObject, String)]) -> Result<Vec<NhPosition>, String> {
    let Some((last_page, _)) = pages.last() else {
        return Err("nh_us_positions_empty_pages".to_owned());
    };
    if !last_page.get("Output_0").is_some_and(NhJson::is_object) {
        return Err("nh_us_positions_missing_summary".to_owned());
    }
    let usd = currency_for_market(Market::Us)?;
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (page, rsp_cd) in pages {
        let rows = match page.get("Output_1") {
            Some(NhJson::Array(arr)) => arr.as_slice(),
            None | Some(NhJson::Null) if rsp_cd == "13578" => &[],
            _ => return Err("nh_us_positions_invalid_output_1".to_owned()),
        };
        for item in rows {
            let Some(row) = item.as_object() else {
                return Err("nh_us_position_invalid_row".to_owned());
            };
            if row.get("fc_sec_trd_nat_cd").and_then(NhJson::as_str) != Some("200")
                || row.get("cur_cd").and_then(NhJson::as_str) != Some("USD")
            {
                return Err("nh_us_position_country_or_currency_mismatch".to_owned());
            }
            let sym = row
                .get("iem_cd")
                .and_then(NhJson::as_str)
                .filter(|s| is_valid_us_symbol(s))
                .ok_or_else(|| "nh_us_position_invalid_symbol".to_owned())?;
            if !seen.insert(sym.to_owned()) {
                return Err("nh_us_position_duplicate_symbol".to_owned());
            }
            let qty = parse_whole_u64(row.get("cns_bse_bnc_qty"), "cns_bse_bnc_qty")?;
            let sellable = parse_whole_u64(row.get("sll_pbl_qty1"), "sll_pbl_qty1")?;
            if sellable > qty {
                return Err("nh_us_sellable_exceeds_quantity".to_owned());
            }
            let avg = parse_non_negative_decimal(row.get("fc_phs_uit_pr"), "fc_phs_uit_pr")?;
            let last = parse_non_negative_decimal(row.get("fc_sec_end_pr"), "fc_sec_end_pr")?;
            let val = parse_non_negative_decimal(row.get("fc_eal_amt"), "fc_eal_amt")?;
            let name = parse_position_name(row.get("iem_nm"))?;
            out.push(NhPosition {
                symbol: sym.to_owned(),
                name,
                market: Market::Us,
                quantity: u64_to_qty(qty, "cns_bse_bnc_qty")?,
                sellable: u64_to_qty(sellable, "sll_pbl_qty1")?,
                average_price: decimal_to_price(avg, &usd, "fc_phs_uit_pr")?,
                last_price: decimal_to_price(last, &usd, "fc_sec_end_pr")?,
                market_value: decimal_to_money(val, &usd, "fc_eal_amt")?,
            });
        }
    }
    Ok(out)
}

fn parse_position_name(raw: Option<&NhJson>) -> Result<String, String> {
    match raw {
        None | Some(NhJson::Null) => Ok(String::new()),
        Some(NhJson::String(s)) if s.chars().any(char::is_control) => {
            Err("nh_invalid_position_name".to_owned())
        }
        Some(NhJson::String(s)) => Ok(s.clone()),
        Some(_) => Err("nh_invalid_position_name".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::{collect_and_group_kr_positions, Serialize};
    use crate::adapters::nh::json::parse_json_reject_duplicate_keys;

    #[derive(Serialize)]
    struct Page<'a> {
        #[serde(rename = "Output_0")]
        summary: std::collections::BTreeMap<String, String>,
        #[serde(rename = "Output_1")]
        rows: &'a [Row],
    }

    #[derive(Serialize)]
    struct Row {
        iem_cd: &'static str,
        itg_bnc_qty: &'static str,
        phs_pr: &'static str,
        now_pr: &'static str,
        eal_amt: &'static str,
    }

    #[test]
    fn sold_lots_do_not_conflict_with_remaining_lots() -> Result<(), String> {
        let group = |rows: &[Row]| {
            let page = Page {
                summary: Default::default(),
                rows,
            };
            let body = serde_json::to_vec(&page).map_err(|e| e.to_string())?;
            collect_and_group_kr_positions(&[(
                parse_json_reject_duplicate_keys(&body)?,
                "00000".into(),
            )])
        };
        let sold = Row {
            iem_cd: "A00088K",
            itg_bnc_qty: "0",
            phs_pr: "0",
            now_pr: "0",
            eal_amt: "0",
        };
        assert!(group(std::slice::from_ref(&sold))?.is_empty());
        let remaining = Row {
            iem_cd: "00088K",
            itg_bnc_qty: "2",
            phs_pr: "10",
            now_pr: "12",
            eal_amt: "24",
        };
        let positions = group(&[sold, remaining])?;
        assert_eq!(positions.len(), 1);
        assert_eq!(positions.get("00088K").ok_or("missing lot")?.quantity, 2);
        Ok(())
    }
}
