//! Pure NH KR/US reconciliation row matching enforcing direct `mkt:<no>` linkage or unique
//! unassigned day-list matching with fingerprint-verified economic terms.
use std::collections::BTreeSet;

use qb_types::Currency;
use rust_decimal::Decimal;

use crate::{
    adapters::nh::{
        env::NhKrVenue,
        json::{NhJson, NhJsonObject},
        read_orders_parse::{
            compute_kr_touched, compute_us_touched, parse_single_kr_row, parse_single_us_row,
        },
        read_parse::{
            currency_for_market, normalize_kr_symbol, optional_non_empty_str,
            parse_non_negative_decimal, parse_optional_parent_order_no, parse_optional_whole_u64,
            parse_order_number_preserving_zeros, parse_whole_u64,
        },
        reconcile_kr_scope::{select_unknown_scope_row, KrNumber, OrderIdMatch},
        types::NhOrderLifecycleStatus,
    },
    core::Market,
    order::{OrderSide, OrderType},
};

pub(crate) struct EvaluatedNhReconcile {
    /// Ledger `vendor_id`: exact `mkt:<raw>`/`us:<raw>` preserved verbatim; for a KR `unknown`
    /// day-scope match it is `mkt:<raw>` when the row has `mkt_orr_no`, else `itg:<raw>`.
    pub(crate) vendor_id: String,
    pub(crate) symbol: String,
    pub(crate) accepted_qty: u64,
    pub(crate) filled: u64,
    pub(crate) cancelled: u64,
    pub(crate) remaining: u64,
}

pub(crate) struct KrReconcileCriteria<'a> {
    pub(crate) id_match: &'a OrderIdMatch,
    pub(crate) account_no: &'a str,
    pub(crate) symbol: &'a str,
    pub(crate) side: OrderSide,
    pub(crate) quantity: u64,
    pub(crate) price: Decimal,
    pub(crate) kr_venue: NhKrVenue,
    pub(crate) trade_date: &'a str,
}

struct KrDirectMatch<'a> {
    row: &'a NhJsonObject,
    symbol: String,
    side: Option<&'a str>,
}

struct KrScopeRow<'a> {
    row: &'a NhJsonObject,
    has_explicit_mkt_no: bool,
}

/// Only a verified, numberless original can return Ok(None). Every malformed
/// or ambiguous candidate is an error, never evidence of non-submission.
pub(super) fn evaluate_kr_reconcile_rows(
    criteria: &KrReconcileCriteria<'_>,
    rows: &[NhJsonObject],
    linked: &BTreeSet<KrNumber>,
) -> Result<Option<EvaluatedNhReconcile>, String> {
    let expected_side = match criteria.side {
        OrderSide::Buy => "매수",
        OrderSide::Sell => "매도",
    };
    let expected_venue = criteria.kr_venue.as_wire_str();
    let touched = compute_kr_touched(rows)?;
    let krw = currency_for_market(Market::Kr)?;
    let direct_no = criteria.id_match.exact_order_no();
    let mut direct_matches = Vec::new();
    let mut same_scope_rows = Vec::new();

    for row in rows {
        verify_kr_row_trade_date(row, criteria.trade_date)?;
        if let Some(acct) = optional_non_empty_str(row.get("act_no"))? {
            if acct != criteria.account_no {
                return Err("nh_reconcile_row_account_mismatch".to_owned());
            }
        }
        if parse_optional_parent_order_no(row.get("org_itg_orr_no"), 11)?.is_some() {
            continue;
        }
        let row_mkt_no = parse_optional_parent_order_no(row.get("mkt_orr_no"), 10)
            .map_err(|_| "nh_reconcile_kr_invalid_mkt_no".to_owned())?;
        let raw_sym = row
            .get("iem_cd")
            .and_then(NhJson::as_str)
            .ok_or_else(|| "nh_reconcile_kr_missing_symbol".to_owned())?;
        let sym = normalize_kr_symbol(raw_sym)
            .ok_or_else(|| "nh_reconcile_kr_invalid_symbol".to_owned())?;
        let row_side = optional_non_empty_str(row.get("sby_dit_cd_nm"))?;
        if row_mkt_no
            .as_ref()
            .is_some_and(|(_, num)| Some(*num) == direct_no)
        {
            direct_matches.push(KrDirectMatch {
                row,
                symbol: sym.clone(),
                side: row_side,
            });
        }
        if sym == criteria.symbol {
            match row_side {
                Some(s) if s == expected_side => same_scope_rows.push(KrScopeRow {
                    row,
                    has_explicit_mkt_no: row_mkt_no.is_some(),
                }),
                Some("매수" | "매도") => {}
                _ => return Err("nh_reconcile_kr_invalid_side".to_owned()),
            }
        }
    }

    let (matched, vendor_id) = match criteria.id_match {
        OrderIdMatch::Exact { exact_order_id, .. } => {
            let row = select_kr_matched_row(
                criteria,
                expected_side,
                expected_venue,
                &direct_matches,
                &same_scope_rows,
            )?;
            (row, exact_order_id.clone())
        }
        OrderIdMatch::UnknownByScope { expected_itg_no } => {
            let candidates = unassigned_originals(same_scope_rows, criteria, linked)?;
            if candidates.is_empty() && expected_itg_no.is_none() {
                return Ok(None);
            }
            let found = select_unknown_scope_row(*expected_itg_no, &candidates)?;
            (found.row, found.vendor_id)
        }
    };
    build_kr_evidence(matched, vendor_id, &touched, &krw).map(Some)
}

fn unassigned_originals<'a>(
    same_scope_rows: Vec<KrScopeRow<'a>>,
    criteria: &KrReconcileCriteria<'_>,
    linked: &BTreeSet<KrNumber>,
) -> Result<Vec<&'a NhJsonObject>, String> {
    let mut candidates = Vec::new();
    for scope in same_scope_rows {
        let row = scope.row;
        let qty = parse_whole_u64(row.get("orr_qty"), "orr_qty")?;
        let price = parse_non_negative_decimal(row.get("orr_pr"), "orr_pr")?;
        let venue = optional_non_empty_str(row.get("rmt_mkt_cd"))?
            .and_then(NhKrVenue::parse_wire)
            .ok_or_else(|| "nh_reconcile_invalid_venue".to_owned())?;
        let (_, itg) = parse_order_number_preserving_zeros(row.get("itg_orr_no"), 11)
            .ok_or_else(|| "nh_kr_order_invalid_itg_orr_no".to_owned())?;
        let mkt = parse_optional_parent_order_no(row.get("mkt_orr_no"), 10)?;
        if qty == criteria.quantity
            && price == criteria.price
            && venue == criteria.kr_venue
            && !linked.contains(&KrNumber::Integrated(itg))
            && !mkt.is_some_and(|(_, id)| linked.contains(&KrNumber::Market(id)))
        {
            candidates.push(row);
        }
    }
    Ok(candidates)
}

fn build_kr_evidence(
    matched: &NhJsonObject,
    vendor_id: String,
    touched: &BTreeSet<u64>,
    krw: &Currency,
) -> Result<EvaluatedNhReconcile, String> {
    let parsed = parse_single_kr_row(matched, touched, krw)?;
    let accepted_qty = parse_whole_u64(matched.get("orr_qty"), "orr_qty")?;
    let filled = parse_whole_u64(matched.get("tot_cns_qty"), "tot_cns_qty")?;
    let remaining = parse_whole_u64(matched.get("ny_cns_qty"), "ny_cns_qty")?;
    let cancelled = parse_optional_whole_u64(matched.get("can_qty"), "can_qty")?;
    let evidence = EvaluatedNhReconcile {
        vendor_id,
        symbol: parsed.symbol,
        accepted_qty,
        filled,
        cancelled,
        remaining,
    };
    if parsed.status == NhOrderLifecycleStatus::Unknown
        && !(parsed.order_type == Some(OrderType::Limit)
            && verified_open_cancel(matched, &evidence, Market::Kr)?)
    {
        return Err("nh_reconcile_kr_row_status_unknown".to_owned());
    }
    Ok(evidence)
}

fn select_kr_matched_row<'a>(
    criteria: &KrReconcileCriteria<'_>,
    expected_side: &str,
    expected_venue: &str,
    direct_matches: &[KrDirectMatch<'a>],
    same_scope_rows: &[KrScopeRow<'a>],
) -> Result<&'a NhJsonObject, String> {
    if direct_matches.len() > 1 {
        return Err("nh_kr_order_linkage_ambiguous".to_owned());
    }
    let matched = if let [hit] = direct_matches {
        if hit.symbol != criteria.symbol {
            return Err("nh_reconcile_symbol_mismatch".to_owned());
        }
        if hit.side != Some(expected_side) {
            return Err("nh_reconcile_side_mismatch".to_owned());
        }
        hit.row
    } else {
        match same_scope_rows {
            [] => return Err("nh_reconcile_order_not_found".to_owned()),
            [only] => {
                if only.has_explicit_mkt_no {
                    return Err("nh_kr_order_linkage_ambiguous".to_owned());
                }
                only.row
            }
            _ => return Err("nh_kr_order_linkage_ambiguous".to_owned()),
        }
    };
    verify_kr_row_terms(matched, criteria, expected_venue)?;
    Ok(matched)
}

fn verify_kr_row_trade_date(row: &NhJsonObject, expected_date: &str) -> Result<(), String> {
    for key in ["orr_dt", "ord_dt", "trd_dt"] {
        match row.get(key) {
            None | Some(NhJson::Null) => {}
            Some(NhJson::String(s)) => {
                let trimmed = s.trim();
                if !trimmed.is_empty() && trimmed != expected_date {
                    return Err("nh_kr_reconcile_trade_date_mismatch".to_owned());
                }
            }
            Some(NhJson::Number(num)) => {
                if num != expected_date {
                    return Err("nh_kr_reconcile_trade_date_mismatch".to_owned());
                }
            }
            Some(NhJson::Bool(_) | NhJson::Array(_) | NhJson::Object(_)) => {
                return Err("nh_kr_reconcile_trade_date_mismatch".to_owned());
            }
        }
    }
    Ok(())
}

fn verify_kr_row_terms(
    row: &NhJsonObject,
    criteria: &KrReconcileCriteria<'_>,
    expected_venue: &str,
) -> Result<(), String> {
    let qty = parse_whole_u64(row.get("orr_qty"), "orr_qty")?;
    if qty != criteria.quantity {
        return Err("nh_reconcile_qty_mismatch".to_owned());
    }
    let pr = parse_non_negative_decimal(row.get("orr_pr"), "orr_pr")?;
    if pr != criteria.price {
        return Err("nh_reconcile_price_mismatch".to_owned());
    }
    let venue = optional_non_empty_str(row.get("rmt_mkt_cd"))?;
    if venue != Some(expected_venue) {
        return Err("nh_reconcile_venue_mismatch".to_owned());
    }
    Ok(())
}

/// Evaluates raw US `unexecuted` rows by original order number (preserving exact `us:<raw>` key).
pub(crate) fn evaluate_us_reconcile_rows(
    vendor_id: &str,
    target_order_no: u64,
    expected_symbol: &str,
    expected_side: OrderSide,
    rows: &[NhJsonObject],
) -> Result<EvaluatedNhReconcile, String> {
    let touched = compute_us_touched(rows)?;
    let usd = currency_for_market(Market::Us)?;
    let mut candidates = Vec::new();
    for row in rows {
        if row.get("fc_sec_trd_nat_cd").and_then(NhJson::as_str) != Some("200") {
            return Err("nh_reconcile_us_country_mismatch".to_owned());
        }
        if parse_optional_parent_order_no(row.get("org_orr_no"), 10)?.is_some() {
            continue;
        }
        let (_, ord_num) = parse_order_number_preserving_zeros(row.get("orr_no"), 10)
            .ok_or_else(|| "nh_reconcile_us_invalid_orr_no".to_owned())?;
        if ord_num == target_order_no {
            candidates.push(row);
        }
    }
    let matched = match candidates.as_slice() {
        [] => return Err("nh_reconcile_order_not_found".to_owned()),
        [only] => *only,
        _ => return Err("nh_reconcile_ambiguous_us_candidates".to_owned()),
    };
    let parsed = parse_single_us_row(matched, &touched, &usd)?;
    if parsed.symbol != expected_symbol {
        return Err("nh_reconcile_symbol_mismatch".to_owned());
    }
    if parsed.side != Some(expected_side) {
        return Err("nh_reconcile_side_mismatch".to_owned());
    }
    let accepted_qty = parse_whole_u64(matched.get("orr_qty"), "orr_qty")?;
    let filled = parse_whole_u64(matched.get("cns_qty"), "cns_qty")?;
    let remaining = parse_whole_u64(matched.get("ny_cns_orr_qty"), "ny_cns_orr_qty")?;
    let cancelled = parse_optional_whole_u64(matched.get("can_qty"), "can_qty")?;
    let evidence = EvaluatedNhReconcile {
        vendor_id: vendor_id.to_owned(),
        symbol: parsed.symbol,
        accepted_qty,
        filled,
        cancelled,
        remaining,
    };
    if parsed.status == NhOrderLifecycleStatus::Unknown
        && !(parsed.order_type == Some(OrderType::Limit)
            && verified_open_cancel(matched, &evidence, Market::Us)?)
    {
        return Err("nh_reconcile_us_row_status_unknown".to_owned());
    }
    Ok(evidence)
}

// The read-only API leaves partial cancellation status unknown. Reconciliation can attribute
// cumulative quantity from a matched original row with exact conservation and clean terms.
fn verified_open_cancel(
    row: &NhJsonObject,
    ev: &EvaluatedNhReconcile,
    market: Market,
) -> Result<bool, String> {
    if ev.remaining == 0
        || ev.cancelled == 0
        || ev
            .filled
            .checked_add(ev.cancelled)
            .and_then(|n| n.checked_add(ev.remaining))
            != Some(ev.accepted_qty)
        || parse_optional_whole_u64(row.get("cor_qty"), "cor_qty")? != 0
    {
        return Ok(false);
    }
    let disqualifiers: &[&str] = match market {
        Market::Kr => &["cor_can_dit_cd_nm", "orr_rjt_rsn_cd_nm"],
        Market::Us => &[
            "cor_can_dit_cd",
            "cor_can_dit_nm",
            "rjt_rsn_cts",
            "orr_sts_nm",
        ],
        Market::Crypto => return Ok(false),
    };
    for field in disqualifiers {
        if optional_non_empty_str(row.get(*field))?.is_some() {
            return Ok(false);
        }
    }
    Ok(match market {
        Market::Kr => parse_optional_parent_order_no(row.get("mo_itg_orr_no"), 11)?.is_none(),
        Market::Us => optional_non_empty_str(row.get("oss_ato_orr_sts_cd"))? != Some("2"),
        Market::Crypto => false,
    })
}
