//! Deduplicated LS Securities KR (`t0424`) and US (`COSOQ00201OutBlock4`) position page parsers.
use std::collections::BTreeMap;

use qb_types::Currency;
use serde_json::{Map, Value};

use crate::{
    adapters::ls::{
        parse::{
            currency_for_market, decimal_to_money, decimal_to_price, is_valid_us_symbol,
            normalize_kr_symbol, parse_non_negative_decimal, parse_whole_u64, required_str,
            u64_to_qty,
        },
        read_parse::extract_us_block_rows,
        types::LsPosition,
    },
    core::Market,
};

const KR_ROW_KEY_FIELDS: &[&str] = &["expcode", "jangb", "loandt", "lastdt"];
const US_ROW_KEY_FIELDS: &[&str] = &[
    "ShtnIsuNo",
    "IsuNo",
    "CrcyCode",
    "AstkBalTpCode",
    "FcurrMktCode",
    "LoanDt",
    "LoanDtlClssCode",
    "DueDt",
];

pub(crate) fn parse_kr_positions_pages(
    pages: &[Map<String, Value>],
) -> Result<Vec<LsPosition>, String> {
    let krw = currency_for_market(Market::Kr)?;
    let mut deduped: BTreeMap<Vec<String>, &Map<String, Value>> = BTreeMap::new();
    let mut order = Vec::new();
    for page in pages {
        let rows = page
            .get("t0424OutBlock1")
            .and_then(Value::as_array)
            .ok_or_else(|| "ls_invalid_t0424OutBlock1".to_owned())?;
        for item in rows {
            let row = item
                .as_object()
                .ok_or_else(|| "ls_invalid_t0424_row".to_owned())?;
            insert_deduped_row(&mut deduped, &mut order, row, KR_ROW_KEY_FIELDS, "kr")?;
        }
    }
    order
        .into_iter()
        .map(|key| {
            let row = deduped
                .get(&key)
                .ok_or_else(|| "ls_position_dedup_missing".to_owned())?;
            parse_kr_position_row(row, &krw)
        })
        .collect()
}

fn parse_kr_position_row(row: &Map<String, Value>, krw: &Currency) -> Result<LsPosition, String> {
    let symbol = normalize_kr_symbol(required_str(row, "expcode")?)
        .ok_or_else(|| "ls_invalid_kr_position_symbol".to_owned())?;
    let name = required_str(row, "hname")?.to_owned();
    let qty = parse_whole_u64(row.get("janqty"), "janqty")?;
    let sellable = parse_whole_u64(row.get("mdposqt"), "mdposqt")?;
    if sellable > qty {
        return Err("ls_kr_sellable_exceeds_qty".to_owned());
    }
    let avg = parse_non_negative_decimal(row.get("pamt"), "pamt")?;
    let last = parse_non_negative_decimal(row.get("price"), "price")?;
    let mkt = parse_non_negative_decimal(row.get("appamt"), "appamt")?;
    Ok(LsPosition {
        symbol,
        name,
        market: Market::Kr,
        quantity: u64_to_qty(qty, "janqty")?,
        sellable: u64_to_qty(sellable, "mdposqt")?,
        average_price: decimal_to_price(avg, krw, "pamt")?,
        last_price: decimal_to_price(last, krw, "price")?,
        market_value: decimal_to_money(mkt, krw, "appamt")?,
    })
}

pub(crate) fn parse_us_positions_pages(
    pages: &[Map<String, Value>],
) -> Result<Vec<LsPosition>, String> {
    let usd = currency_for_market(Market::Us)?;
    let mut deduped: BTreeMap<Vec<String>, &Map<String, Value>> = BTreeMap::new();
    let mut order = Vec::new();
    for page in pages {
        let rows = extract_us_block_rows(page, "COSOQ00201OutBlock4")?;
        for row in rows {
            insert_deduped_row(&mut deduped, &mut order, row, US_ROW_KEY_FIELDS, "us")?;
        }
    }
    let mut out = Vec::new();
    for key in order {
        let row = deduped
            .get(&key)
            .ok_or_else(|| "ls_position_dedup_missing".to_owned())?;
        if required_str(row, "CrcyCode")? != "USD" {
            continue;
        }
        let symbol = required_str(row, "ShtnIsuNo")?;
        if !is_valid_us_symbol(symbol) {
            return Err("ls_invalid_us_position_symbol".to_owned());
        }
        let name = required_str(row, "JpnMktHanglIsuNm")?.to_owned();
        let qty = parse_whole_u64(row.get("AstkBalQty"), "AstkBalQty")?;
        let sellable = parse_whole_u64(row.get("AstkSellAbleQty"), "AstkSellAbleQty")?;
        if sellable > qty {
            return Err("ls_us_sellable_exceeds_qty".to_owned());
        }
        let avg = parse_non_negative_decimal(row.get("FcstckUprc"), "FcstckUprc")?;
        let last = parse_non_negative_decimal(row.get("OvrsScrtsCurpri"), "OvrsScrtsCurpri")?;
        let mkt = parse_non_negative_decimal(row.get("FcurrEvalAmt"), "FcurrEvalAmt")?;
        out.push(LsPosition {
            symbol: symbol.to_owned(),
            name,
            market: Market::Us,
            quantity: u64_to_qty(qty, "AstkBalQty")?,
            sellable: u64_to_qty(sellable, "AstkSellAbleQty")?,
            average_price: decimal_to_price(avg, &usd, "FcstckUprc")?,
            last_price: decimal_to_price(last, &usd, "OvrsScrtsCurpri")?,
            market_value: decimal_to_money(mkt, &usd, "FcurrEvalAmt")?,
        });
    }
    Ok(out)
}

fn insert_deduped_row<'a>(
    deduped: &mut BTreeMap<Vec<String>, &'a Map<String, Value>>,
    order: &mut Vec<Vec<String>>,
    row: &'a Map<String, Value>,
    key_fields: &[&str],
    label: &str,
) -> Result<(), String> {
    let key: Vec<String> = key_fields
        .iter()
        .map(|k| match row.get(*k) {
            Some(Value::String(s)) => s.trim().to_owned(),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::Null) | None => String::new(),
            Some(other) => other.to_string(),
        })
        .collect();
    if let Some(existing) = deduped.get(&key) {
        if *existing != row {
            return Err(format!("ls_{label}_conflicting_duplicate_position_row"));
        }
    } else {
        deduped.insert(key.clone(), row);
        order.push(key);
    }
    Ok(())
}
