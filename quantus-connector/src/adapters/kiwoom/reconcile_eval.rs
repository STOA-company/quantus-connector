//! Pure exact-quantity conservation evaluator for Kiwoom KR `kt00007` and US `ust21150` rows.
use std::collections::BTreeSet;

use qb_types::Currency;
use serde_json::{Map, Value};

use crate::{
    adapters::kiwoom::{
        parse::{
            is_valid_kr_order_no, normalize_kr_symbol, parse_kr_whole_field,
            parse_optional_signed_price, required_str, u64_to_qty,
        },
        read_us_orders::parse_us_order_row,
        types::{KiwoomOrderLifecycleStatus, KiwoomOrderRow, KiwoomOrderType},
    },
    core::Market,
    order::OrderSide,
};

pub(crate) struct EvaluatedKiwoomOrder {
    pub(crate) row: KiwoomOrderRow,
    pub(crate) quantity: u64,
    pub(crate) filled: u64,
    pub(crate) cancelled: u64,
    pub(crate) remaining: u64,
    pub(crate) confirmed_cancels: Vec<(String, u64)>,
    pub(crate) explicit_cancel_quantities: bool,
}

struct KrCancelEval {
    status: KiwoomOrderLifecycleStatus,
    cancelled: u64,
    confirmed_cancels: Vec<(String, u64)>,
}

/// Evaluates KR `kt00007` rows with strict linked cancel verification and conservation
/// `filled + cancelled + remaining == quantity`.
pub(crate) fn evaluate_kr_kt00007(
    rows: &[Value],
    order_id: &str,
    expected_code: &str,
    krw: &Currency,
) -> Result<EvaluatedKiwoomOrder, String> {
    let mut objects = Vec::with_capacity(rows.len());
    for raw in rows {
        let obj = raw
            .as_object()
            .ok_or_else(|| "kiwoom_kt00007_non_object_row".to_owned())?;
        objects.push(obj);
    }
    let mine: Vec<&Map<String, Value>> = objects
        .iter()
        .copied()
        .filter(|obj| obj.get("ord_no").and_then(Value::as_str) == Some(order_id))
        .collect();
    let [primary] = mine.as_slice() else {
        return Err("kiwoom_kt00007_order_not_uniquely_found".to_owned());
    };
    let primary_stk = required_str(primary.get("stk_cd"), "stk_cd")?;
    let Some(primary_code) = normalize_kr_symbol(primary_stk) else {
        return Err("kiwoom_kt00007_invalid_stk_cd".to_owned());
    };
    if primary_code != expected_code {
        return Err("kiwoom_kt00007_symbol_mismatch".to_owned());
    }

    let quantity = parse_kr_whole_field(primary.get("ord_qty"), "ord_qty")?;
    let filled = parse_kr_whole_field(primary.get("cntr_qty"), "cntr_qty")?;
    let remaining = parse_kr_whole_field(primary.get("ord_remnq"), "ord_remnq")?;

    let changes = linked_changes(&objects, order_id);

    let eval = if quantity > 0 && filled == quantity && remaining == 0 {
        KrCancelEval {
            status: KiwoomOrderLifecycleStatus::Filled,
            cancelled: 0,
            confirmed_cancels: Vec::new(),
        }
    } else {
        evaluate_kr_cancel_conservation(
            &changes,
            order_id,
            expected_code,
            quantity,
            filled,
            remaining,
        )?
    };

    let fill_price = if filled == 1 {
        parse_optional_signed_price(primary.get("cntr_uv"), krw, "cntr_uv")?
    } else {
        None
    };
    let price = parse_optional_signed_price(primary.get("ord_uv"), krw, "ord_uv")?;
    let row = KiwoomOrderRow {
        order_id: order_id.to_owned(),
        symbol: expected_code.to_owned(),
        market: Market::Kr,
        side: parse_kr_ledger_side(primary.get("io_tp_nm")),
        order_type: parse_kr_ledger_type(primary.get("trde_tp")),
        price,
        quantity: u64_to_qty(quantity, "ord_qty")?,
        filled: u64_to_qty(filled, "cntr_qty")?,
        cancelled: u64_to_qty(eval.cancelled, "cancelled")?,
        remaining: u64_to_qty(remaining, "ord_remnq")?,
        fill_price,
        status: eval.status,
    };
    Ok(EvaluatedKiwoomOrder {
        row,
        quantity,
        filled,
        cancelled: eval.cancelled,
        remaining,
        confirmed_cancels: eval.confirmed_cancels,
        explicit_cancel_quantities: changes.iter().all(|change| {
            change
                .get("cnfm_qty")
                .and_then(Value::as_str)
                .is_some_and(|qty| !qty.trim().is_empty())
        }),
    })
}

fn linked_changes<'a>(
    objects: &[&'a Map<String, Value>],
    order_id: &str,
) -> Vec<&'a Map<String, Value>> {
    objects
        .iter()
        .copied()
        .filter(|obj| {
            obj.get("ori_ord").and_then(Value::as_str) == Some(order_id)
                && obj
                    .get("mdfy_cncl")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
        })
        .collect()
}

fn evaluate_kr_cancel_conservation(
    changes: &[&Map<String, Value>],
    order_id: &str,
    expected_code: &str,
    quantity: u64,
    filled: u64,
    remaining: u64,
) -> Result<KrCancelEval, String> {
    let (confirmed, cancel_rows) = collect_confirmed_kr_cancels(changes, order_id, expected_code)?;
    let mut cancelled = 0_u64;
    for &(_, qty) in &cancel_rows {
        cancelled = cancelled
            .checked_add(qty)
            .ok_or_else(|| "kiwoom_kt00007_cancel_qty_overflow".to_owned())?;
    }
    let accounted = filled
        .checked_add(cancelled)
        .and_then(|s| s.checked_add(remaining));
    if !confirmed || quantity == 0 || accounted != Some(quantity) {
        return Ok(KrCancelEval {
            status: KiwoomOrderLifecycleStatus::Unknown,
            cancelled: 0,
            confirmed_cancels: Vec::new(),
        });
    }
    let status = if cancelled > 0 && remaining == 0 {
        KiwoomOrderLifecycleStatus::Cancelled
    } else if remaining > 0 && (changes.is_empty() || cancelled > 0) {
        if filled > 0 {
            KiwoomOrderLifecycleStatus::Partial
        } else {
            KiwoomOrderLifecycleStatus::Open
        }
    } else {
        KiwoomOrderLifecycleStatus::Unknown
    };
    if status == KiwoomOrderLifecycleStatus::Unknown {
        Ok(KrCancelEval {
            status,
            cancelled: 0,
            confirmed_cancels: Vec::new(),
        })
    } else {
        Ok(KrCancelEval {
            status,
            cancelled,
            confirmed_cancels: cancel_rows,
        })
    }
}

fn collect_confirmed_kr_cancels(
    changes: &[&Map<String, Value>],
    order_id: &str,
    expected_code: &str,
) -> Result<(bool, Vec<(String, u64)>), String> {
    if changes.is_empty() {
        return Ok((true, Vec::new()));
    }
    let mut seen_ids = BTreeSet::new();
    let mut present_count = 0usize;
    let mut absent_count = 0usize;
    for row in changes {
        let Some(kind) = row.get("mdfy_cncl").and_then(Value::as_str).map(str::trim) else {
            return Ok((false, Vec::new()));
        };
        if !matches!(kind, "취소" | "취소확인") {
            return Ok((false, Vec::new()));
        }
        let Some(code) = row
            .get("stk_cd")
            .and_then(Value::as_str)
            .and_then(normalize_kr_symbol)
        else {
            return Ok((false, Vec::new()));
        };
        if code != expected_code || row.get("dmst_stex_tp").and_then(Value::as_str) != Some("KRX") {
            return Ok((false, Vec::new()));
        }
        let Some(cancel_no) = row.get("ord_no").and_then(Value::as_str) else {
            return Ok((false, Vec::new()));
        };
        if cancel_no == order_id || !is_valid_kr_order_no(cancel_no) || !seen_ids.insert(cancel_no)
        {
            return Ok((false, Vec::new()));
        }
        match row.get("cnfm_qty") {
            None | Some(Value::Null) => absent_count += 1,
            Some(Value::String(s)) if s.trim().is_empty() => absent_count += 1,
            Some(Value::String(_)) => present_count += 1,
            Some(Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
                return Ok((false, Vec::new()));
            }
        }
    }
    if present_count > 0 && absent_count > 0 {
        return Ok((false, Vec::new()));
    }
    let use_cnfm = present_count == changes.len();
    let mut out = Vec::with_capacity(changes.len());
    for row in changes {
        let cancel_no = required_str(row.get("ord_no"), "ord_no")?;
        let qty = if use_cnfm {
            parse_kr_whole_field(row.get("cnfm_qty"), "cnfm_qty")?
        } else {
            parse_kr_whole_field(row.get("ord_qty"), "ord_qty")?
        };
        out.push((cancel_no.to_owned(), qty));
    }
    Ok((true, out))
}

/// Evaluates US `ust21150` rows for one exact `(order_id, symbol)` match.
pub(crate) fn evaluate_us_ust21150(
    rows: &[Value],
    order_id: &str,
    expected_symbol: &str,
    usd: &Currency,
) -> Result<EvaluatedKiwoomOrder, String> {
    let mut matched = Vec::new();
    for raw in rows {
        let obj = raw
            .as_object()
            .ok_or_else(|| "kiwoom_ust21150_non_object_row".to_owned())?;
        if obj.get("ord_no").and_then(Value::as_str) == Some(order_id)
            && obj.get("stk_cd").and_then(Value::as_str) == Some(expected_symbol)
        {
            matched.push(obj);
        }
    }
    let [primary] = matched.as_slice() else {
        return Err("kiwoom_ust21150_order_not_uniquely_found".to_owned());
    };
    let (row, quantity, filled, remaining) = parse_us_order_row(primary, usd)?;
    Ok(EvaluatedKiwoomOrder {
        row,
        quantity,
        filled,
        cancelled: 0,
        remaining,
        confirmed_cancels: Vec::new(),
        explicit_cancel_quantities: false,
    })
}

fn parse_kr_ledger_side(raw: Option<&Value>) -> Option<OrderSide> {
    let text = raw?.as_str()?.trim();
    if text.contains("매수") {
        Some(OrderSide::Buy)
    } else if text.contains("매도") {
        Some(OrderSide::Sell)
    } else {
        None
    }
}

fn parse_kr_ledger_type(raw: Option<&Value>) -> Option<KiwoomOrderType> {
    match raw?.as_str()?.trim() {
        "보통" | "지정가" => Some(KiwoomOrderType::Limit),
        "시장가" => Some(KiwoomOrderType::Market),
        _ => None,
    }
}
