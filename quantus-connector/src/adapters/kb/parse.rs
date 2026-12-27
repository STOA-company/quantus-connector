//! Exact `Decimal` parsers and KB fail-closed safety guards (`SSQM2952`, `SPQM2226`, `SKQM3350`).
use qb_types::{Currency, Money, Price, Qty};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::kb::types::KbOrderLifecycleStatus,
    core::{parse_strict_decimal, Market},
};

const KR_HOLDING_QTY_FIELDS: &[&str] = &["hld_q", "ordr_psbl_q", "nstmt_s_q", "nstmt_b_q", "ec_q"];

const KR_HOLDING_QTY_P6_FIELDS: &[&str] = &[
    "hld_q_p6",
    "ordr_psbl_q_p6",
    "nstmt_s_q_p6",
    "nstmt_b_q_p6",
    "ec_q_p6",
];

const US_VALUATION_TOTAL_FIELDS: &[&str] = &[
    "tl_scrts_exch_val_amt",
    "tl_krw_val_amt",
    "tl_asts_exch_val_amt",
    "asts_val_amt",
];

const US_DISPLACED_STOCK_FIELDS: &[&str] =
    &["is_cd", "is_nm", "frgn_hld_q_p6", "frgn_ordr_psbl_q_p6"];

const US_FUNDING_PADDING_AMOUNTS: &[&str] = &[
    "fcrncy_rcvbl_ordr_psbl_amt_p2",
    "fcrncy_tfnd",
    "fcrncy_use_psbl_amt_p2",
    "fcrncy_unty_ordr_psbl_amt_p2",
];

/// Parses a JSON string or integer token as a finite non-negative `Decimal` (zero floats).
pub(crate) fn parse_nonneg_decimal(value: Option<&Value>, label: &str) -> Result<Decimal, String> {
    let text = match value {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Number(n)) => n.to_string(),
        _ => return Err(label.to_owned()),
    };
    let Some(dec) = parse_strict_decimal(&text) else {
        return Err(label.to_owned());
    };
    if dec < Decimal::ZERO {
        return Err(label.to_owned());
    }
    Ok(dec)
}

/// Parses a JSON string or integer token as a non-negative whole `u64` (rejects fractional values).
pub(crate) fn parse_nonneg_whole(value: Option<&Value>, label: &str) -> Result<u64, String> {
    let dec = parse_nonneg_decimal(value, label)?;
    if !dec.fract().is_zero() {
        return Err(label.to_owned());
    }
    u64::try_from(dec).map_err(|_| label.to_owned())
}

/// Parses an optional positive price (`None`, `""`, `"0"`, `0` -> `Ok(None)`; negative/garbage -> `Err`).
pub(crate) fn parse_optional_price(
    value: Option<&Value>,
    label: &str,
) -> Result<Option<Decimal>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(v) => {
            let dec = parse_nonneg_decimal(Some(v), label)?;
            if dec.is_zero() {
                Ok(None)
            } else {
                Ok(Some(dec))
            }
        }
    }
}

pub(crate) fn parse_positive_whole_qty(qty: &Qty, label: &str) -> Result<u64, String> {
    let text = qty.value();
    let Some(dec) = parse_strict_decimal(&text) else {
        return Err(label.to_owned());
    };
    if dec <= Decimal::ZERO || !dec.fract().is_zero() {
        return Err(label.to_owned());
    }
    u64::try_from(dec).map_err(|_| label.to_owned())
}

/// Formats a normalized decimal string into [`Qty`].
pub(crate) fn u64_to_qty(value: u64, label: &str) -> Result<Qty, String> {
    Qty::parse(&value.to_string()).map_err(|_| label.to_owned())
}

/// Formats a normalized decimal string into [`Price`].
pub(crate) fn decimal_to_price(
    value: Decimal,
    currency: Currency,
    label: &str,
) -> Result<Price, String> {
    Price::parse(&value.normalize().to_string(), currency).map_err(|_| label.to_owned())
}

/// Formats a normalized decimal string into [`Money`].
pub(crate) fn decimal_to_money(
    value: Decimal,
    currency: Currency,
    label: &str,
) -> Result<Money, String> {
    Money::parse(&value.normalize().to_string(), currency).map_err(|_| label.to_owned())
}

/// Returns the canonical currency for a KB stock market (`KRW` for KR, `USD` for US).
pub(crate) fn currency_for_kb_market(market: Market) -> Result<Currency, String> {
    let code = match market {
        Market::Kr => "KRW",
        Market::Us => "USD",
        Market::Crypto => return Err("unsupported_market".to_owned()),
    };
    Currency::new(code).map_err(|_| "kb_invalid_currency".to_owned())
}

/// Single fail-closed guard for `SSQM2952` KR holding quantity semantics.
///
/// Refuses any nonzero quantity across all 10 base/`_p6` fields or any positive `val_amt`.
pub(crate) fn verify_ssqm2952_kr_quantities(rows: &[Map<String, Value>]) -> Result<(), String> {
    for row in rows {
        for field in KR_HOLDING_QTY_FIELDS {
            let val = parse_nonneg_decimal(row.get(*field), "kb_ssqm2952_invalid_qty")?;
            if !val.is_zero() {
                return Err("kb_kr_quantity_semantics_unverified".to_owned());
            }
        }
        for field in KR_HOLDING_QTY_P6_FIELDS {
            if let Some(raw) = row.get(*field) {
                let val = parse_nonneg_decimal(Some(raw), "kb_ssqm2952_invalid_qty_p6")?;
                if !val.is_zero() {
                    return Err("kb_kr_quantity_semantics_unverified".to_owned());
                }
            }
        }
        let val_amt = parse_nonneg_decimal(row.get("val_amt"), "kb_ssqm2952_invalid_val_amt")?;
        if val_amt > Decimal::ZERO {
            return Err("kb_kr_quantity_semantics_unverified".to_owned());
        }
    }
    Ok(())
}

/// Guards against disguised empty `SPQM2226` foreign holdings.
///
/// Rejects empty `Record2` whenever `grid_cnt2 != 0`, any valuation total is positive/invalid,
/// `Record1` exceeds 5 rows, or any funding row contains displaced stock fields or non-numeric text.
pub(crate) fn verify_spqm2226_empty_foreign_holdings(
    page: &Map<String, Value>,
) -> Result<(), String> {
    let Some(record2) = page.get("Record2").and_then(Value::as_array) else {
        return Ok(());
    };
    if !record2.is_empty() {
        return Ok(());
    }
    let err = || "kb_us_empty_holdings_disguised".to_owned();
    let count = parse_nonneg_whole(page.get("grid_cnt2"), "kb_us_empty_holdings_disguised")?;
    if count != 0 {
        return Err(err());
    }
    for field in US_VALUATION_TOTAL_FIELDS {
        if let Some(val) = page.get(*field) {
            let total = parse_nonneg_decimal(Some(val), "kb_us_empty_holdings_disguised")?;
            if total > Decimal::ZERO {
                return Err(err());
            }
        }
    }
    let Some(funding_val) = page.get("Record1") else {
        return Ok(());
    };
    let Some(funding) = funding_val.as_array() else {
        return Err(err());
    };
    if funding.len() > 5 {
        return Err(err());
    }
    for item in funding {
        let Some(row) = item.as_object() else {
            return Err(err());
        };
        verify_spqm2226_funding_row(row)?;
    }
    Ok(())
}

fn verify_spqm2226_funding_row(row: &Map<String, Value>) -> Result<(), String> {
    let err = || "kb_us_empty_holdings_disguised".to_owned();
    for (key, value) in row {
        if key == "crncy_clsf_nm" {
            continue;
        }
        if US_DISPLACED_STOCK_FIELDS.contains(&key.as_str()) {
            let blank = match value {
                Value::Null => true,
                Value::String(s) => s.trim().is_empty(),
                Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_) => false,
            };
            if !blank {
                return Err(err());
            }
            continue;
        }
        parse_nonneg_decimal(Some(value), "kb_us_empty_holdings_disguised")?;
    }
    Ok(())
}

/// Validates `SKQM3350` 10-slot funding rows, verifies zero padding, and returns conservative USD cash
/// (`min(fcrncy_tfnd, fcrncy_use_psbl_amt_p2)`).
pub(crate) fn parse_skqm3350_usd_cash(data: &Map<String, Value>) -> Result<Decimal, String> {
    let Some(rows) = data.get("Record1").and_then(Value::as_array) else {
        return Err("kb_us_funding_missing_record1".to_owned());
    };
    if rows.len() > 10 {
        return Err("kb_us_funding_rows_exceed_limit".to_owned());
    }
    let mut active_count: u64 = 0;
    let mut usd_cash: Option<Decimal> = None;
    for item in rows {
        let Some(row) = item.as_object() else {
            return Err("kb_us_funding_row_not_object".to_owned());
        };
        let Some(currency) = row.get("crncy_cd").and_then(Value::as_str) else {
            return Err("kb_us_funding_missing_currency".to_owned());
        };
        let trimmed = currency.trim();
        if trimmed.is_empty() {
            verify_skqm3350_padding_row(row)?;
            continue;
        }
        active_count += 1;
        if trimmed == "USD" {
            if usd_cash.is_some() {
                return Err("kb_us_funding_duplicate_usd_row".to_owned());
            }
            let tfnd = parse_nonneg_decimal(row.get("fcrncy_tfnd"), "kb_us_funding_invalid_tfnd")?;
            let usable = parse_nonneg_decimal(
                row.get("fcrncy_use_psbl_amt_p2"),
                "kb_us_funding_invalid_usable",
            )?;
            usd_cash = Some(tfnd.min(usable));
        }
    }
    let expected = parse_nonneg_whole(data.get("grid_cnt"), "kb_us_funding_invalid_grid_cnt")?;
    if expected != active_count {
        return Err("kb_us_funding_grid_cnt_mismatch".to_owned());
    }
    usd_cash.ok_or_else(|| "kb_us_funding_missing_usd_row".to_owned())
}

fn verify_skqm3350_padding_row(row: &Map<String, Value>) -> Result<(), String> {
    let Some(nation) = row.get("ntn_nm").and_then(Value::as_str) else {
        return Err("kb_us_funding_padding_corrupt".to_owned());
    };
    if !nation.trim().is_empty() {
        return Err("kb_us_funding_padding_corrupt".to_owned());
    }
    for field in US_FUNDING_PADDING_AMOUNTS {
        let amount = parse_nonneg_decimal(row.get(*field), "kb_us_funding_padding_corrupt")?;
        if !amount.is_zero() {
            return Err("kb_us_funding_padding_corrupt".to_owned());
        }
    }
    Ok(())
}

/// Classifies KB order lifecycle status from exact whole quantities obeying conservation and
/// explicit broker rejection markers:
///
/// - `filled + confirmed_cancelled + remaining > quantity` or `quantity == 0` -> `Err("kb_ledger_quantities_inconsistent")`
/// - `filled == 0 && confirmed_cancelled == 0 && remaining == 0 && rejected_marker` -> `Rejected`
/// - `filled + confirmed_cancelled + remaining < quantity` (unaccounted gap) -> `Unknown`
/// - `remaining == 0 && confirmed_cancelled == 0` -> `Filled`
/// - `remaining == 0 && confirmed_cancelled > 0` -> `Cancelled`
/// - `filled == 0 && confirmed_cancelled == 0 && remaining == quantity` -> `Open`
/// - otherwise (`remaining > 0` with `filled > 0` or `confirmed_cancelled > 0`) -> `Partial`
pub(crate) fn classify_kb_quantity_status(
    quantity: u64,
    filled: u64,
    confirmed_cancelled: u64,
    remaining: u64,
    rejected_marker: bool,
) -> Result<KbOrderLifecycleStatus, String> {
    let accounted = filled
        .checked_add(confirmed_cancelled)
        .and_then(|partial| partial.checked_add(remaining))
        .ok_or_else(|| "kb_ledger_quantities_inconsistent".to_owned())?;
    if quantity == 0 || accounted > quantity {
        return Err("kb_ledger_quantities_inconsistent".to_owned());
    }
    if accounted < quantity {
        if rejected_marker && filled == 0 && confirmed_cancelled == 0 && remaining == 0 {
            return Ok(KbOrderLifecycleStatus::Rejected);
        }
        return Ok(KbOrderLifecycleStatus::Unknown);
    }
    if remaining == 0 {
        return Ok(if confirmed_cancelled == 0 {
            KbOrderLifecycleStatus::Filled
        } else {
            KbOrderLifecycleStatus::Cancelled
        });
    }
    if filled == 0 && confirmed_cancelled == 0 {
        return Ok(KbOrderLifecycleStatus::Open);
    }
    Ok(KbOrderLifecycleStatus::Partial)
}
