//! Pure row evaluation and arithmetic status derivation for Meritz KR/US order history.
use std::collections::BTreeMap;

use qb_types::Currency;
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::meritz::{
        env::RowUsVenue,
        parse::{
            classify_us_overseas_row, decimal_to_qty, extract_us_history_symbol_and_venue,
            normalize_kr_symbol, parse_meritz_order_no_val, parse_non_negative_decimal,
            parse_optional_positive_price, parse_whole_u64, OverseasRowScope,
        },
        read_orders::EvaluatedMeritzOrder,
        read_orders_children::{
            apply_us_stat_and_modify, collect_kr_children, collect_us_children, parse_fill_price,
            parse_side, record_parent, row_str, UsStatusMut,
        },
        types::{MeritzOrderLifecycleStatus, MeritzOrderRow, MeritzOrderType},
    },
    core::Market,
};

const KR_LIMIT_CODE: &str = "01";

type UsChildMap<'a> = BTreeMap<(String, u64), Vec<&'a Map<String, Value>>>;

pub(crate) fn evaluate_kr_order_rows(
    rows: &[Map<String, Value>],
    krw: &Currency,
) -> Result<Vec<EvaluatedMeritzOrder>, String> {
    let mut touched: BTreeMap<u64, Vec<&Map<String, Value>>> = BTreeMap::new();
    for row in rows {
        match row_str(row, "rctf_cncl_cls_code") {
            Some("1") => {}
            Some("2" | "3") => {
                let (parent_no, _) = parse_meritz_order_no_val(row.get("orgl_oder_no"))
                    .ok_or_else(|| "meritz_kr_invalid_orgl_oder_no".to_owned())?;
                touched.entry(parent_no).or_default().push(row);
            }
            _ => return Err("meritz_kr_invalid_rctf_cncl_cls_code".to_owned()),
        }
    }
    let mut seen: BTreeMap<(String, u64), &Map<String, Value>> = BTreeMap::new();
    let mut out = Vec::new();
    for row in rows {
        if row_str(row, "rctf_cncl_cls_code") == Some("1") {
            let eval = eval_single_kr_row(row, &touched, krw)?;
            record_parent(
                &mut seen,
                &mut out,
                eval,
                row,
                "meritz_kr_duplicate_order_conflict",
            )?;
        }
    }
    Ok(out)
}

fn eval_single_kr_row(
    row: &Map<String, Value>,
    touched: &BTreeMap<u64, Vec<&Map<String, Value>>>,
    krw: &Currency,
) -> Result<EvaluatedMeritzOrder, String> {
    let (order_no_u64, order_id) = parse_meritz_order_no_val(row.get("oder_no"))
        .ok_or_else(|| "meritz_kr_invalid_oder_no".to_owned())?;
    let symbol = row_str(row, "iscd")
        .and_then(normalize_kr_symbol)
        .ok_or_else(|| "meritz_kr_invalid_iscd".to_owned())?;
    let quantity = Decimal::from(parse_whole_u64(row.get("odqt"), "odqt")?);
    let filled = Decimal::from(parse_whole_u64(
        row.get("total_cntg_qty"),
        "total_cntg_qty",
    )?);
    let venue_remaining = Decimal::from(parse_whole_u64(row.get("ncnt_qty"), "ncnt_qty")?);
    let children = collect_kr_children(&symbol, touched.get(&order_no_u64))?;
    let kr_stat = row_str(row, "oder_pros_stat_cls_code");
    let rejected = kr_stat == Some("3");
    let unreceived_or_unknown =
        !matches!(kr_stat, Some("1" | "2" | "3")) || children.unreceived_or_unknown;
    let has_touched = children.cancelled > Decimal::ZERO || children.modified;
    let (mut status, mut remaining) = derive_order_status(
        rejected,
        quantity,
        filled,
        children.cancelled,
        Some(venue_remaining),
        has_touched,
    );
    if children.modified || unreceived_or_unknown {
        status = MeritzOrderLifecycleStatus::Unknown;
        remaining = None;
    }
    let price = parse_optional_positive_price(row.get("oder_unpr"), krw, "oder_unpr")?;
    let fill_price = parse_fill_price(row, filled, "cntg_unpr", krw)?;
    Ok(EvaluatedMeritzOrder {
        order_no_u64,
        row: MeritzOrderRow {
            order_id,
            symbol,
            market: Market::Kr,
            side: parse_side(row_str(row, "deal_cls_code")),
            order_type: (row_str(row, "oder_cls_code") == Some(KR_LIMIT_CODE))
                .then_some(MeritzOrderType::Limit),
            quantity: decimal_to_qty(quantity, "odqt")?,
            filled: decimal_to_qty(filled, "filled")?,
            cancelled: decimal_to_qty(children.cancelled, "cancelled")?,
            remaining: remaining
                .map(|r| decimal_to_qty(r, "remaining"))
                .transpose()?,
            price,
            fill_price,
            order_date: None,
            us_venue: None,
            status,
        },
        quantity,
        remaining,
        confirmed_cancels: children.confirmed_cancels,
    })
}

pub(crate) fn evaluate_us_order_rows(
    rows: &[Map<String, Value>],
    usd: &Currency,
) -> Result<Vec<EvaluatedMeritzOrder>, String> {
    let mut us_rows = Vec::new();
    for row in rows {
        match classify_us_overseas_row(row)? {
            OverseasRowScope::UsUsd => us_rows.push(row),
            OverseasRowScope::NonUs => {}
        }
    }
    let mut touched: UsChildMap<'_> = BTreeMap::new();
    for &row in &us_rows {
        let row_kind = row_str(row, "oder_rctf_cncl_cls_code");
        if !matches!(row_kind, Some("0" | "1" | "2")) {
            return Err("meritz_us_invalid_rctf_cncl_cls_code".to_owned());
        }
        if matches!(row_kind, Some("1" | "2")) {
            let (parent_no, _) = parse_meritz_order_no_val(row.get("orgl_oder_no"))
                .ok_or_else(|| "meritz_us_invalid_orgl_oder_no".to_owned())?;
            let (child_symbol, child_venue) = extract_us_history_symbol_and_venue(row)?;
            if matches!(child_venue, RowUsVenue::InvalidOrConflicting) {
                return Err("meritz_us_conflicting_venue".to_owned());
            }
            touched
                .entry((child_symbol, parent_no))
                .or_default()
                .push(row);
        }
    }
    let mut seen: BTreeMap<(String, u64), &Map<String, Value>> = BTreeMap::new();
    let mut out = Vec::new();
    for &row in &us_rows {
        if matches!(row_str(row, "oder_rctf_cncl_cls_code"), Some("0" | "1")) {
            let eval = eval_single_us_row(row, &touched, usd)?;
            record_parent(
                &mut seen,
                &mut out,
                eval,
                row,
                "meritz_us_duplicate_order_conflict",
            )?;
        }
    }
    Ok(out)
}

fn eval_single_us_row(
    row: &Map<String, Value>,
    touched: &UsChildMap<'_>,
    usd: &Currency,
) -> Result<EvaluatedMeritzOrder, String> {
    let (order_no_u64, order_id) = parse_meritz_order_no_val(row.get("oder_no"))
        .ok_or_else(|| "meritz_us_invalid_oder_no".to_owned())?;
    let (symbol, row_venue) = extract_us_history_symbol_and_venue(row)?;
    let us_venue = match row_venue {
        RowUsVenue::Known(v) => Some(v),
        RowUsVenue::Unspecified => None,
        RowUsVenue::InvalidOrConflicting => return Err("meritz_us_conflicting_venue".to_owned()),
    };
    let quantity = parse_non_negative_decimal(row.get("oder_dqty"), "oder_dqty")?;
    let filled = parse_non_negative_decimal(row.get("cntg_dqty"), "cntg_dqty")?;
    let mut children = collect_us_children(touched.get(&(symbol.clone(), order_no_u64)))?;
    let stat = row_str(row, "ovrs_stck_oder_stat_cls_code");
    let has_touched = children.cancelled > Decimal::ZERO || children.modified;
    let (mut status, mut remaining) = derive_order_status(
        matches!(stat, Some("1" | "2")),
        quantity,
        filled,
        children.cancelled,
        None,
        has_touched,
    );
    let mut st = UsStatusMut {
        children: &mut children,
        status: &mut status,
        remaining: &mut remaining,
    };
    apply_us_stat_and_modify(stat, quantity, filled, &mut st);
    let price =
        parse_optional_positive_price(row.get("ovrs_stck_oder_prc"), usd, "ovrs_stck_oder_prc")?;
    let fill_price = parse_fill_price(row, filled, "cntg_crnc_prc", usd)?;
    Ok(EvaluatedMeritzOrder {
        order_no_u64,
        row: MeritzOrderRow {
            order_id,
            symbol,
            market: Market::Us,
            side: parse_side(row_str(row, "seln_byov_clcd")),
            order_type: (row_str(row, "aspr_type_code") == Some("2"))
                .then_some(MeritzOrderType::Limit),
            quantity: decimal_to_qty(quantity, "oder_dqty")?,
            filled: decimal_to_qty(filled, "cntg_dqty")?,
            cancelled: decimal_to_qty(children.cancelled, "cancelled")?,
            remaining: remaining
                .map(|r| decimal_to_qty(r, "remaining"))
                .transpose()?,
            price,
            fill_price,
            order_date: row_str(row, "oder_date").map(str::to_owned),
            us_venue,
            status,
        },
        quantity,
        remaining,
        confirmed_cancels: children.confirmed_cancels,
    })
}

fn derive_order_status(
    rejected: bool,
    quantity: Decimal,
    filled: Decimal,
    cancelled: Decimal,
    venue_remaining: Option<Decimal>,
    touched: bool,
) -> (MeritzOrderLifecycleStatus, Option<Decimal>) {
    use MeritzOrderLifecycleStatus as S;
    if rejected {
        return (S::Rejected, Some(Decimal::ZERO));
    }
    let Some(used) = filled.checked_add(cancelled).filter(|&u| u <= quantity) else {
        return (S::Unknown, None);
    };
    let left = quantity - used;
    if let Some(vr) = venue_remaining {
        if (!touched && vr != left) || (left.is_zero() && !vr.is_zero()) {
            return (S::Unknown, None);
        }
    }
    if left.is_zero() {
        let st = if cancelled > Decimal::ZERO {
            S::Cancelled
        } else {
            S::Filled
        };
        return (st, Some(Decimal::ZERO));
    }
    let st = if filled > Decimal::ZERO {
        S::Partial
    } else {
        S::Open
    };
    (st, Some(left))
}
