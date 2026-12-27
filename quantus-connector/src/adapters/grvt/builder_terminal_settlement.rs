//! GRVT daily builder fee settlement reconciliation model (exact `Decimal` only).
use std::collections::{BTreeMap, BTreeSet};

use rust_decimal::Decimal;
use serde_json::{json, Value};

use crate::{
    adapters::grvt::{builder_terminal::GrvtBuilderMarketKind, env::format_grvt_decimal},
    core::{is_clean_text, parse_strict_decimal, ConnectorError},
};

/// Single fill fee record used in daily builder settlement reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtFillFeeRecord {
    pub trade_id: String,
    pub instrument: String,
    pub notional_usd: Decimal,
    pub fee_paid_usd: Decimal,
    pub builder_fee_usd: Decimal,
    pub settled_date_utc: String,
}

impl GrvtFillFeeRecord {
    /// Parses a JSON fill record strictly using exact `Decimal` strings or integers.
    pub fn from_json_value(raw: &Value) -> Result<Self, ConnectorError> {
        let obj = raw
            .as_object()
            .ok_or_else(|| ConnectorError::invalid_config("invalid_grvt_fill_record"))?;
        let str_field = |k: &str| {
            obj.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_owned)
                .ok_or_else(|| ConnectorError::invalid_config("invalid_grvt_fill_record"))
        };
        let dec_field = |k: &str| match obj.get(k) {
            Some(Value::String(s)) => parse_strict_decimal(s.trim())
                .ok_or_else(|| ConnectorError::invalid_config("invalid_grvt_fill_record")),
            Some(Value::Number(n)) => parse_strict_decimal(&n.to_string())
                .ok_or_else(|| ConnectorError::invalid_config("invalid_grvt_fill_record")),
            Some(Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_)) | None => {
                Err(ConnectorError::invalid_config("invalid_grvt_fill_record"))
            }
        };
        Ok(Self {
            trade_id: str_field("trade_id")?,
            instrument: str_field("instrument")?,
            notional_usd: dec_field("notional_usd")?,
            fee_paid_usd: dec_field("fee_paid_usd")?,
            builder_fee_usd: dec_field("builder_fee_usd")?,
            settled_date_utc: str_field("settled_date_utc")?,
        })
    }
}

/// Exact `Decimal` daily builder fee settlement summary with duplicate and cap-breach alerts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrvtDailySettlementSummary {
    pub settled_date_utc: String,
    pub market_kind: GrvtBuilderMarketKind,
    pub cap_tenths_bp: u32,
    pub fill_count: usize,
    pub unique_trade_count: usize,
    pub duplicate_trade_ids: Vec<String>,
    pub cap_exceeded_trade_ids: Vec<String>,
    pub total_notional_usd: Decimal,
    pub total_fee_paid_usd: Decimal,
    pub total_builder_fee_usd: Decimal,
    pub effective_builder_bps: Decimal,
    pub alerts: Vec<String>,
}

impl GrvtDailySettlementSummary {
    pub fn has_alerts(&self) -> bool {
        !self.alerts.is_empty()
    }

    /// Serializes this summary with all monetary and bps fields as exact decimal strings.
    pub fn to_json_value(&self) -> Value {
        json!({
            "settled_date_utc": self.settled_date_utc,
            "market_kind": self.market_kind.as_str(),
            "cap_tenths_bp": self.cap_tenths_bp,
            "fill_count": self.fill_count,
            "unique_trade_count": self.unique_trade_count,
            "duplicate_trade_ids": self.duplicate_trade_ids,
            "cap_exceeded_trade_ids": self.cap_exceeded_trade_ids,
            "total_notional_usd": format_grvt_decimal(self.total_notional_usd),
            "total_fee_paid_usd": format_grvt_decimal(self.total_fee_paid_usd),
            "total_builder_fee_usd": format_grvt_decimal(self.total_builder_fee_usd),
            "effective_builder_bps": format_grvt_decimal(self.effective_builder_bps),
            "alerts": self.alerts,
        })
    }
}

/// Aggregates a UTC day's GRVT fills, flags duplicate `trade_id`s, and alerts on fee-cap breaches.
pub fn summarize_grvt_daily_settlement(
    settled_date_utc: &str,
    market_kind: GrvtBuilderMarketKind,
    records: &[GrvtFillFeeRecord],
) -> Result<GrvtDailySettlementSummary, ConnectorError> {
    if !is_valid_utc_date(settled_date_utc) {
        return Err(ConnectorError::invalid_config(
            "invalid_grvt_settlement_date",
        ));
    }
    let cap_tenths_bp = market_kind.max_fee_tenths_bp();
    let cap_fraction = Decimal::new(i64::from(cap_tenths_bp), 5);
    let cap_bps = Decimal::new(i64::from(cap_tenths_bp), 1);
    let mut seen: BTreeMap<&str, &GrvtFillFeeRecord> = BTreeMap::new();
    let mut duplicates: BTreeSet<String> = BTreeSet::new();
    let mut cap_exceeded: BTreeSet<String> = BTreeSet::new();
    let mut total_notional = Decimal::ZERO;
    let mut total_fee_paid = Decimal::ZERO;
    let mut total_builder_fee = Decimal::ZERO;
    for rec in records {
        validate_fill_record(rec, settled_date_utc)?;
        // The spot cap is ten times the perp cap, so a perp fill must not be judged by it.
        if market_kind == GrvtBuilderMarketKind::Spot && is_perp_instrument(&rec.instrument) {
            return Err(ConnectorError::invalid_config(
                "grvt_settlement_market_kind_mismatch",
            ));
        }
        if let Some(first) = seen.insert(&rec.trade_id, rec) {
            // Different amounts under one trade id would make the totals depend on row order.
            if first != rec {
                return Err(ConnectorError::invalid_config(
                    "grvt_settlement_conflicting_duplicate",
                ));
            }
            duplicates.insert(rec.trade_id.clone());
            continue;
        }
        total_notional = checked_add_dec(total_notional, rec.notional_usd)?;
        total_fee_paid = checked_add_dec(total_fee_paid, rec.fee_paid_usd)?;
        total_builder_fee = checked_add_dec(total_builder_fee, rec.builder_fee_usd)?;
        let max_builder_fee = rec
            .notional_usd
            .checked_mul(cap_fraction)
            .ok_or_else(|| ConnectorError::invalid_config("grvt_settlement_overflow"))?;
        if rec.builder_fee_usd > max_builder_fee {
            cap_exceeded.insert(rec.trade_id.clone());
        }
    }
    let effective_builder_bps = if total_notional.is_zero() {
        Decimal::ZERO
    } else {
        total_builder_fee
            .checked_mul(Decimal::from(10_000_u32))
            .and_then(|num| num.checked_div(total_notional))
            .ok_or_else(|| ConnectorError::invalid_config("grvt_settlement_overflow"))?
            .normalize()
    };
    let mut alerts = Vec::new();
    for tid in &duplicates {
        alerts.push(format!("duplicate_trade_id:{tid}"));
    }
    for tid in &cap_exceeded {
        alerts.push(format!("builder_fee_cap_exceeded:{tid}"));
    }
    if effective_builder_bps > cap_bps {
        alerts.push("effective_bps_exceeds_cap".to_owned());
    }
    Ok(GrvtDailySettlementSummary {
        settled_date_utc: settled_date_utc.to_owned(),
        market_kind,
        cap_tenths_bp,
        fill_count: records.len(),
        unique_trade_count: seen.len(),
        duplicate_trade_ids: duplicates.into_iter().collect(),
        cap_exceeded_trade_ids: cap_exceeded.into_iter().collect(),
        total_notional_usd: total_notional.normalize(),
        total_fee_paid_usd: total_fee_paid.normalize(),
        total_builder_fee_usd: total_builder_fee.normalize(),
        effective_builder_bps,
        alerts,
    })
}

fn is_perp_instrument(instrument: &str) -> bool {
    instrument.to_ascii_lowercase().ends_with("_perp")
}

fn checked_add_dec(a: Decimal, b: Decimal) -> Result<Decimal, ConnectorError> {
    a.checked_add(b)
        .ok_or_else(|| ConnectorError::invalid_config("grvt_settlement_overflow"))
}

fn validate_fill_record(
    rec: &GrvtFillFeeRecord,
    expected_date: &str,
) -> Result<(), ConnectorError> {
    if !is_clean_text(&rec.trade_id) || !is_clean_text(&rec.instrument) {
        return Err(ConnectorError::invalid_config("invalid_grvt_fill_record"));
    }
    if rec.settled_date_utc != expected_date {
        return Err(ConnectorError::invalid_config(
            "invalid_grvt_settlement_date",
        ));
    }
    if rec.notional_usd <= Decimal::ZERO
        || rec.fee_paid_usd.is_sign_negative()
        || rec.builder_fee_usd.is_sign_negative()
    {
        return Err(ConnectorError::invalid_config("invalid_grvt_fill_record"));
    }
    Ok(())
}

fn is_valid_utc_date(raw: &str) -> bool {
    let parts: Vec<&str> = raw.split('-').collect();
    let [y, m, d] = parts.as_slice() else {
        return false;
    };
    if raw.len() != 10
        || y.len() != 4
        || m.len() != 2
        || d.len() != 2
        || !y.bytes().all(|b| b.is_ascii_digit())
        || !m.bytes().all(|b| b.is_ascii_digit())
        || !d.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let (Ok(year), Ok(month), Ok(day)) = (y.parse::<u32>(), m.parse::<u32>(), d.parse::<u32>())
    else {
        return false;
    };
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year(year) => 29,
        2 => 28,
        _ => return false,
    };
    (1..=max_day).contains(&day)
}

const fn is_leap_year(year: u32) -> bool {
    (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400)
}
