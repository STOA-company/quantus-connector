//! KB KR holdings from `SSQM2952` rows which prove their own quantity.
//!
//! KB's public pages do not say which quantity field is the real holding. A public client which
//! was run against a real account reads `ec_q`, with `hld_q` as the settled part. That is not an
//! official statement, so each nonzero row has to satisfy both identities before it counts:
//!
//! - `ec_q = hld_q + nstmt_b_q - nstmt_s_q`
//! - `val_amt = ec_q * now_prc`
//!
//! A row which breaks one makes the whole snapshot unknown, with a reason naming the identity.
use std::collections::BTreeSet;

use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::kb::{
        env::normalize_kb_symbol,
        parse::{
            currency_for_kb_market, decimal_to_money, decimal_to_price, parse_nonneg_decimal,
            parse_nonneg_whole, u64_to_qty,
        },
        types::KbPosition,
    },
    core::Market,
};

pub(crate) fn parse_ssqm2952_kr_holdings(
    rows: &[Map<String, Value>],
) -> Result<Vec<KbPosition>, String> {
    let mut held = Vec::new();
    let mut seen = BTreeSet::new();
    for row in rows {
        if let Some(position) = parse_row(row)? {
            if !seen.insert(position.symbol.clone()) {
                return Err("kb_kr_holding_duplicate_symbol".to_owned());
            }
            held.push(position);
        }
    }
    Ok(held)
}

fn whole(row: &Map<String, Value>, field: &str) -> Result<u64, String> {
    let value = parse_nonneg_whole(row.get(field), "kb_ssqm2952_invalid_qty")?;
    // The `_p6` twin carries fractional shares, which a whole-share holding must not hide.
    if let Some(raw) = row.get(&format!("{field}_p6")) {
        let exact = parse_nonneg_decimal(Some(raw), "kb_ssqm2952_invalid_qty_p6")?;
        if exact != Decimal::from(value) {
            return Err("kb_kr_holding_fractional_quantity".to_owned());
        }
    }
    Ok(value)
}

fn parse_row(row: &Map<String, Value>) -> Result<Option<KbPosition>, String> {
    let held = whole(row, "ec_q")?;
    let settled = whole(row, "hld_q")?;
    let sellable = whole(row, "ordr_psbl_q")?;
    let selling = whole(row, "nstmt_s_q")?;
    let buying = whole(row, "nstmt_b_q")?;
    let value = parse_nonneg_decimal(row.get("val_amt"), "kb_ssqm2952_invalid_val_amt")?;
    if settled.checked_add(buying) != held.checked_add(selling) {
        return Err("kb_kr_holding_quantity_identity_mismatch".to_owned());
    }
    if held == 0 {
        return if value.is_zero() && sellable == 0 {
            Ok(None)
        } else {
            Err("kb_kr_holding_value_without_quantity".to_owned())
        };
    }
    let code = row
        .get("is_cd")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let symbol = normalize_kb_symbol(Market::Kr, code)
        .ok_or_else(|| "kb_kr_holding_unrecognized_symbol".to_owned())?;
    if sellable > held {
        return Err("kb_kr_holding_sellable_exceeds_quantity".to_owned());
    }
    let last = parse_nonneg_decimal(row.get("now_prc"), "kb_kr_holding_invalid_now_prc")?;
    if last.checked_mul(Decimal::from(held)) != Some(value) {
        return Err("kb_kr_holding_value_identity_mismatch".to_owned());
    }
    let average = parse_nonneg_decimal(row.get("byng_avr_prc"), "kb_kr_holding_invalid_avg_prc")?;
    let name = row
        .get("is_nm")
        .and_then(Value::as_str)
        .ok_or_else(|| "kb_kr_holding_missing_name".to_owned())?;
    let krw = currency_for_kb_market(Market::Kr)?;
    Ok(Some(KbPosition {
        symbol,
        name: name.to_owned(),
        market: Market::Kr,
        quantity: u64_to_qty(held, "kb_kr_holding_qty")?,
        sellable: u64_to_qty(sellable, "kb_kr_holding_sellable")?,
        average_price: decimal_to_price(average, krw.clone(), "kb_kr_holding_avg_price")?,
        last_price: decimal_to_price(last, krw.clone(), "kb_kr_holding_last_price")?,
        market_value: decimal_to_money(value, krw, "kb_kr_holding_market_value")?,
    }))
}
