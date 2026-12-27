//! Pure NH KR/US order row parsers, `touched` set computation, and `_us_cancel_closed`.
use std::collections::BTreeSet;

use qb_types::Currency;

use crate::{
    adapters::nh::{
        env::NhKrVenue,
        json::{NhJson, NhJsonObject},
        read_parse::{
            currency_for_market, decimal_to_price, is_valid_us_symbol, normalize_kr_symbol,
            optional_non_empty_str, parse_non_negative_decimal, parse_optional_parent_order_no,
            parse_optional_positive_decimal, parse_optional_whole_u64,
            parse_order_number_preserving_zeros, parse_whole_u64, u64_to_qty,
        },
        types::{NhOrderLifecycleStatus, NhOrderRow},
    },
    core::Market,
    order::{OrderSide, OrderType},
};

/// Inputs for [`nh_us_cancel_closed`] mirroring the reference US cancellation check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NhUsCancelEvidence<'a> {
    pub quantity: u64,
    pub filled: u64,
    pub remaining: u64,
    pub cancelled: u64,
    pub corrected: u64,
    pub rjt_rsn_cts: Option<&'a str>,
    pub oss_ato_orr_sts_cd: Option<&'a str>,
    pub has_org_orr_no: bool,
}

/// Exact Rust mirror of the reference US cancellation check.
///
/// An ORIGINAL US row (no `org_orr_no`) whose quantities close as `filled + cancelled == quantity`
/// with `remaining == 0`, `cancelled > 0`, `corrected == 0`, no rejection reason (`rjt_rsn_cts`),
/// and `oss_ato_orr_sts_cd != "2"` is confirmed cancelled.
pub fn nh_us_cancel_closed(ev: &NhUsCancelEvidence<'_>) -> bool {
    ev.quantity > 0
        && ev.cancelled > 0
        && ev.remaining == 0
        && ev.filled.checked_add(ev.cancelled) == Some(ev.quantity)
        && ev.corrected == 0
        && ev
            .rjt_rsn_cts
            .is_none_or(|s| !s.chars().any(char::is_control) && s.trim().is_empty())
        && ev
            .oss_ato_orr_sts_cd
            .is_none_or(|s| !s.chars().any(char::is_control) && s.trim() != "2")
        && !ev.has_org_orr_no
}

pub(crate) fn compute_kr_touched(rows: &[NhJsonObject]) -> Result<BTreeSet<u64>, String> {
    let mut touched = BTreeSet::new();
    for row in rows {
        for key in ["org_itg_orr_no", "mo_itg_orr_no"] {
            if let Some((_, num)) = parse_optional_parent_order_no(row.get(key), 11)? {
                touched.insert(num);
            }
        }
    }
    Ok(touched)
}

pub(crate) fn compute_us_touched(rows: &[NhJsonObject]) -> Result<BTreeSet<u64>, String> {
    let mut touched = BTreeSet::new();
    for row in rows {
        if let Some((_, num)) = parse_optional_parent_order_no(row.get("org_orr_no"), 10)? {
            touched.insert(num);
        }
    }
    Ok(touched)
}

pub(crate) fn parse_kr_order_rows(
    rows: &[NhJsonObject],
    filter_sym: Option<&str>,
) -> Result<Vec<NhOrderRow>, String> {
    let touched = compute_kr_touched(rows)?;
    let krw = currency_for_market(Market::Kr)?;
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for row in rows {
        let parsed = parse_single_kr_row(row, &touched, &krw)?;
        // One integrated order may be split over venues, so the venue number is part of the key.
        if !seen.insert((parsed.order_id.clone(), parsed.market_order_id.clone())) {
            return Err("nh_kr_order_duplicate_row".to_owned());
        }
        if filter_sym.is_some_and(|want| parsed.symbol != want) {
            continue;
        }
        out.push(parsed);
    }
    Ok(out)
}

struct KrStatusInput {
    quantity: u64,
    filled: u64,
    remaining: u64,
    cancelled: u64,
    corrected: u64,
    changed: bool,
    rejected: bool,
    is_touched: bool,
    has_org_parent: bool,
}

pub(crate) fn parse_single_kr_row(
    row: &NhJsonObject,
    touched: &BTreeSet<u64>,
    krw: &Currency,
) -> Result<NhOrderRow, String> {
    let raw_sym = row
        .get("iem_cd")
        .and_then(NhJson::as_str)
        .ok_or_else(|| "nh_kr_order_missing_symbol".to_owned())?;
    let symbol =
        normalize_kr_symbol(raw_sym).ok_or_else(|| "nh_kr_order_invalid_symbol".to_owned())?;
    let (itg_raw, itg_num) = parse_order_number_preserving_zeros(row.get("itg_orr_no"), 11)
        .ok_or_else(|| "nh_kr_order_invalid_itg_orr_no".to_owned())?;
    let org_parent = parse_optional_parent_order_no(row.get("org_itg_orr_no"), 11)?;
    let market_order_id = parse_optional_parent_order_no(row.get("mkt_orr_no"), 10)?
        .map(|(raw, _)| format!("mkt:{raw}"));
    let quantity = parse_whole_u64(row.get("orr_qty"), "orr_qty")?;
    let filled = parse_whole_u64(row.get("tot_cns_qty"), "tot_cns_qty")?;
    let remaining = parse_whole_u64(row.get("ny_cns_qty"), "ny_cns_qty")?;
    let cancelled = parse_optional_whole_u64(row.get("can_qty"), "can_qty")?;
    let corrected = parse_optional_whole_u64(row.get("cor_qty"), "cor_qty")?;
    let status = classify_kr_row_status(&KrStatusInput {
        quantity,
        filled,
        remaining,
        cancelled,
        corrected,
        changed: optional_non_empty_str(row.get("cor_can_dit_cd_nm"))?.is_some(),
        rejected: optional_non_empty_str(row.get("orr_rjt_rsn_cd_nm"))?.is_some(),
        is_touched: touched.contains(&itg_num),
        has_org_parent: org_parent.is_some(),
    });
    let side = match optional_non_empty_str(row.get("sby_dit_cd_nm"))? {
        Some("매수") => Some(OrderSide::Buy),
        Some("매도") => Some(OrderSide::Sell),
        _ => None,
    };
    let order_type = match optional_non_empty_str(row.get("nmn_pr_tp_cd_nm"))? {
        Some("보통가" | "지정가") => Some(OrderType::Limit),
        _ => None,
    };
    let price_dec = parse_non_negative_decimal(row.get("orr_pr"), "orr_pr")?;
    let parsed_fill_price =
        parse_optional_positive_decimal(row.get("cns_avg_uit_pr"), "cns_avg_uit_pr")?;
    let fill_price = if filled > 0 {
        parsed_fill_price
            .map(|d| decimal_to_price(d, krw, "cns_avg_uit_pr"))
            .transpose()?
    } else {
        None
    };
    let kr_venue = optional_non_empty_str(row.get("rmt_mkt_cd"))?.and_then(NhKrVenue::parse_wire);
    Ok(NhOrderRow {
        order_id: format!("itg:{itg_raw}"),
        market_order_id,
        original_order_id: org_parent.map(|(raw, _)| format!("itg:{raw}")),
        symbol,
        market: Market::Kr,
        side,
        order_type,
        quantity: u64_to_qty(quantity, "orr_qty")?,
        filled: u64_to_qty(filled, "tot_cns_qty")?,
        cancelled: u64_to_qty(cancelled, "can_qty")?,
        remaining: u64_to_qty(remaining, "ny_cns_qty")?,
        price: decimal_to_price(price_dec, krw, "orr_pr")?,
        fill_price,
        kr_venue,
        status,
    })
}

fn classify_kr_row_status(s: &KrStatusInput) -> NhOrderLifecycleStatus {
    let untouched_clean = s.quantity > 0
        && !(s.changed || s.rejected || s.cancelled > 0 || s.corrected > 0 || s.is_touched)
        && s.filled <= s.quantity
        && s.filled.checked_add(s.remaining) == Some(s.quantity);
    if untouched_clean {
        if s.filled == s.quantity {
            return NhOrderLifecycleStatus::Filled;
        }
        if s.remaining > 0 {
            return if s.filled > 0 {
                NhOrderLifecycleStatus::Partial
            } else {
                NhOrderLifecycleStatus::Open
            };
        }
    }
    let cancel_closed = s.quantity > 0
        && s.cancelled > 0
        && s.remaining == 0
        && s.filled.checked_add(s.cancelled) == Some(s.quantity)
        && !(s.changed || s.rejected || s.corrected > 0)
        && !s.has_org_parent;
    if cancel_closed {
        return NhOrderLifecycleStatus::Cancelled;
    }
    NhOrderLifecycleStatus::Unknown
}

pub(crate) fn parse_us_order_rows(
    rows: &[NhJsonObject],
    filter_sym: Option<&str>,
) -> Result<Vec<NhOrderRow>, String> {
    let touched = compute_us_touched(rows)?;
    let usd = currency_for_market(Market::Us)?;
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for row in rows {
        let parsed = parse_single_us_row(row, &touched, &usd)?;
        if !seen.insert(parsed.order_id.clone()) {
            return Err("nh_us_order_duplicate_row".to_owned());
        }
        if filter_sym.is_some_and(|want| parsed.symbol != want) {
            continue;
        }
        out.push(parsed);
    }
    Ok(out)
}

fn classify_us_row_status(ev: &NhUsCancelEvidence<'_>, clean: bool) -> NhOrderLifecycleStatus {
    let (quantity, filled) = (ev.quantity, ev.filled);
    if quantity > 0 && filled.checked_add(ev.remaining) == Some(quantity) && clean {
        if filled == quantity {
            NhOrderLifecycleStatus::Filled
        } else if filled > 0 {
            NhOrderLifecycleStatus::Partial
        } else {
            NhOrderLifecycleStatus::Open
        }
    } else if nh_us_cancel_closed(ev) {
        NhOrderLifecycleStatus::Cancelled
    } else {
        NhOrderLifecycleStatus::Unknown
    }
}

pub(crate) fn parse_single_us_row(
    row: &NhJsonObject,
    touched: &BTreeSet<u64>,
    usd: &Currency,
) -> Result<NhOrderRow, String> {
    if row.get("fc_sec_trd_nat_cd").and_then(NhJson::as_str) != Some("200") {
        return Err("nh_us_order_country_mismatch".to_owned());
    }
    let symbol = row
        .get("iem_cd")
        .and_then(NhJson::as_str)
        .filter(|s| is_valid_us_symbol(s))
        .ok_or_else(|| "nh_us_order_invalid_symbol".to_owned())?;
    let (ord_raw, ord_num) = parse_order_number_preserving_zeros(row.get("orr_no"), 10)
        .ok_or_else(|| "nh_us_order_invalid_orr_no".to_owned())?;
    let org_parent = parse_optional_parent_order_no(row.get("org_orr_no"), 10)?;
    let quantity = parse_whole_u64(row.get("orr_qty"), "orr_qty")?;
    let filled = parse_whole_u64(row.get("cns_qty"), "cns_qty")?;
    let remaining = parse_whole_u64(row.get("ny_cns_orr_qty"), "ny_cns_orr_qty")?;
    let cancelled = parse_optional_whole_u64(row.get("can_qty"), "can_qty")?;
    let corrected = parse_optional_whole_u64(row.get("cor_qty"), "cor_qty")?;
    let rjt_rsn = optional_non_empty_str(row.get("rjt_rsn_cts"))?;
    let sts_cd = optional_non_empty_str(row.get("oss_ato_orr_sts_cd"))?;
    let cor_can_dit_cd = optional_non_empty_str(row.get("cor_can_dit_cd"))?;
    let cor_can_dit_nm = optional_non_empty_str(row.get("cor_can_dit_nm"))?;
    let orr_sts_nm = optional_non_empty_str(row.get("orr_sts_nm"))?;
    let changed = cor_can_dit_cd.is_some()
        || cor_can_dit_nm.is_some()
        || rjt_rsn.is_some()
        || orr_sts_nm.is_some()
        || cancelled > 0
        || corrected > 0;
    let cancel_ev = NhUsCancelEvidence {
        quantity,
        filled,
        remaining,
        cancelled,
        corrected,
        rjt_rsn_cts: rjt_rsn,
        oss_ato_orr_sts_cd: sts_cd,
        has_org_orr_no: org_parent.is_some(),
    };
    let clean = !changed && !touched.contains(&ord_num);
    let status = classify_us_row_status(&cancel_ev, clean);
    let side = match optional_non_empty_str(row.get("oss_sby_dit_cd"))? {
        Some("1") => Some(OrderSide::Sell),
        Some("2") => Some(OrderSide::Buy),
        _ => None,
    };
    let order_type = match optional_non_empty_str(row.get("ahi_nmn_pr_tp_cd"))? {
        Some("00") => Some(OrderType::Limit),
        _ => None,
    };
    let price_dec = parse_non_negative_decimal(row.get("fc_orr_uit_pr"), "fc_orr_uit_pr")?;
    Ok(NhOrderRow {
        order_id: format!("us:{ord_raw}"),
        market_order_id: None,
        original_order_id: org_parent.map(|(raw, _)| format!("us:{raw}")),
        symbol: symbol.to_owned(),
        market: Market::Us,
        side,
        order_type,
        quantity: u64_to_qty(quantity, "orr_qty")?,
        filled: u64_to_qty(filled, "cns_qty")?,
        cancelled: u64_to_qty(cancelled, "can_qty")?,
        remaining: u64_to_qty(remaining, "ny_cns_orr_qty")?,
        price: decimal_to_price(price_dec, usd, "fc_orr_uit_pr")?,
        fill_price: None,
        kr_venue: None,
        status,
    })
}
