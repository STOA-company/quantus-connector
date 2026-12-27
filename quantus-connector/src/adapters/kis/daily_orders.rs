//! KIS domestic daily full-order read-only reconciliation (`GET inquire-daily-ccld`, `VTTC8001R`).
use std::collections::BTreeMap;

use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Currency, Observed, Price, Qty,
};
use serde_json::Value;

use crate::{
    adapters::kis::{
        wire::{
            decode_cursor_pair, encode_cursor_pair, is_valid_kr_symbol, parse_kis_envelope,
            parse_kis_tr_cont, parse_optional_positive_price, parse_whole_u64,
            percent_encode_query_value, validate_mock_scope, validate_yyyymmdd, KisTransport,
        },
        KisOrderStatus,
    },
    core::{ConnectorError, Market, Scope, Venue},
    order::OrderSide,
    page::{collect_pages, Page},
};

const DAILY_CCLD_PATH: &str = "/uapi/domestic-stock/v1/trading/inquire-daily-ccld";
const DAILY_CCLD_MOCK_TR_ID: &str = "VTTC8001R";

/// Query filter for KIS domestic daily order reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KisDailyOrderQuery {
    pub trade_date: String,
    pub symbol: Option<String>,
}

impl KisDailyOrderQuery {
    pub fn all_for_date(trade_date: impl Into<String>) -> Self {
        Self {
            trade_date: trade_date.into(),
            symbol: None,
        }
    }

    pub fn with_symbol(mut self, symbol: impl Into<String>) -> Self {
        self.symbol = Some(symbol.into());
        self
    }
}

/// Verified domestic daily order row parsed from KIS `VTTC8001R` `output1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KisDailyOrderRow {
    pub order_date: String,
    pub order_id: String,
    pub original_order_id: String,
    pub symbol: String,
    pub branch_code: Option<String>,
    pub side: Option<OrderSide>,
    pub order_qty: Qty,
    pub filled_qty: Qty,
    pub remaining_qty: Qty,
    pub cancelled_flag: bool,
    pub order_price: Option<Price>,
    pub avg_fill_price: Option<Price>,
    pub status: KisOrderStatus,
}

/// Complete, deduplicated KIS domestic daily order reconciliation report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KisDailyOrderReconcileReport {
    pub provider: Venue,
    pub market: Market,
    pub trade_date: String,
    pub orders: Vec<KisDailyOrderRow>,
    pub pages_fetched: usize,
    pub complete: bool,
    pub unique_order_count: usize,
    pub open_order_count: usize,
    pub observed_at: UtcInstant,
}

type DailyOrderKey = (String, String, String, String);

struct ParsedDailyRow {
    key: DailyOrderKey,
    raw: serde_json::Map<String, Value>,
    row: KisDailyOrderRow,
    remaining_u64: u64,
}

pub(crate) async fn reconcile_daily_orders<C: Clock + ?Sized>(
    transport: &KisTransport,
    scope: &Scope,
    query: &KisDailyOrderQuery,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<KisDailyOrderReconcileReport>, ConnectorError> {
    validate_mock_scope(scope, Market::Kr)?;
    validate_daily_query(query)?;
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    if let Err(reason) = transport.check_token_valid(now) {
        return Ok(Observed::Unknown { reason });
    }
    let krw = Currency::new("KRW").map_err(|_| ConnectorError::invalid_config("invalid_krw"))?;

    let collected = collect_pages(transport.max_pages, |cursor| {
        fetch_daily_page(transport, query, cursor, &krw, clock, deadline)
    })
    .await;

    let pages = match collected {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };

    match finalize_daily_rows(
        query,
        pages.items,
        pages.pages_fetched,
        pages.last_observed_at,
    ) {
        Ok(report) => Ok(Observed::Known(report)),
        Err(reason) => Ok(Observed::Unknown { reason }),
    }
}

fn validate_daily_query(query: &KisDailyOrderQuery) -> Result<(), ConnectorError> {
    if !validate_yyyymmdd(&query.trade_date) {
        return Err(ConnectorError::invalid_config("invalid_kis_trade_date"));
    }
    if let Some(symbol) = &query.symbol {
        if !is_valid_kr_symbol(symbol) {
            return Err(ConnectorError::unsupported("invalid_kr_stock_symbol"));
        }
    }
    Ok(())
}

async fn fetch_daily_page<C: Clock + ?Sized>(
    transport: &KisTransport,
    query: &KisDailyOrderQuery,
    cursor: Option<String>,
    krw: &Currency,
    clock: &C,
    deadline: Deadline,
) -> Observed<Page<ParsedDailyRow>> {
    let (tr_cont_req, fk100, nk100) = match cursor {
        None => ("", String::new(), String::new()),
        Some(raw) => match decode_cursor_pair(&raw) {
            Some((fk, nk)) => ("N", fk, nk),
            None => {
                return Observed::Unknown {
                    reason: "kis_invalid_cursor_state".to_owned(),
                };
            }
        },
    };
    let target = build_daily_target(transport, query, &fk100, &nk100);
    let resp = match transport
        .send_get(&target, DAILY_CCLD_MOCK_TR_ID, Some(tr_cont_req), deadline)
        .await
    {
        Ok(resp) => resp,
        Err(reason) => return Observed::Unknown { reason },
    };
    let has_more = match parse_kis_tr_cont(&resp.headers) {
        Ok(more) => more,
        Err(reason) => return Observed::Unknown { reason },
    };
    let envelope = match parse_kis_envelope(&resp) {
        Ok(map) => map,
        Err(reason) => return Observed::Unknown { reason },
    };
    let Some(rows_val) = envelope.get("output1").and_then(Value::as_array) else {
        return Observed::Unknown {
            reason: "kis_daily_missing_output1".to_owned(),
        };
    };
    let mut parsed_rows = Vec::with_capacity(rows_val.len());
    for raw_row in rows_val {
        match parse_daily_row(raw_row, &query.trade_date, krw) {
            Ok(parsed) => parsed_rows.push(parsed),
            Err(reason) => return Observed::Unknown { reason },
        }
    }
    let next_cursor = if has_more {
        let next_fk = envelope
            .get("ctx_area_fk100")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let next_nk = envelope
            .get("ctx_area_nk100")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        match encode_cursor_pair(next_fk, next_nk) {
            Some(encoded) => Some(encoded),
            None => {
                return Observed::Unknown {
                    reason: "kis_missing_continuation_cursor".to_owned(),
                };
            }
        }
    } else {
        None
    };
    let Ok(observed_at) = clock.now() else {
        return Observed::Unknown {
            reason: "kis_clock_failure".to_owned(),
        };
    };
    Observed::Known(Page {
        items: parsed_rows,
        end: !has_more,
        next_cursor,
        observed_at,
    })
}

fn build_daily_target(
    transport: &KisTransport,
    query: &KisDailyOrderQuery,
    fk100: &str,
    nk100: &str,
) -> String {
    let pdno = query.symbol.as_deref().unwrap_or("");
    let fk_enc = percent_encode_query_value(fk100);
    let nk_enc = percent_encode_query_value(nk100);
    format!(
        "{DAILY_CCLD_PATH}?CANO={}&ACNT_PRDT_CD={}&INQR_STRT_DT={}&INQR_END_DT={}&SLL_BUY_DVSN_CD=00&INQR_DVSN=01&PDNO={pdno}&CCLD_DVSN=00&ORD_GNO_BRNO=&ODNO=&INQR_DVSN_3=00&INQR_DVSN_1=&EXCG_ID_DVSN_CD=ALL&CTX_AREA_FK100={fk_enc}&CTX_AREA_NK100={nk_enc}",
        transport.account.cano,
        transport.account.acnt_prdt_cd,
        query.trade_date,
        query.trade_date,
    )
}

fn parse_daily_row(
    raw: &Value,
    expected_date: &str,
    krw: &Currency,
) -> Result<ParsedDailyRow, String> {
    let obj = raw
        .as_object()
        .ok_or_else(|| "kis_daily_non_object_row".to_owned())?;
    let ord_dt = required_trimmed_str(obj.get("ord_dt"), "ord_dt")?;
    if ord_dt != expected_date {
        return Err("kis_daily_order_date_mismatch".to_owned());
    }
    let odno = required_trimmed_str(obj.get("odno"), "odno")?;
    let orgn_odno = optional_trimmed_str(obj.get("orgn_odno"), "orgn_odno")?;
    let pdno = required_trimmed_str(obj.get("pdno"), "pdno")?;
    let branch_code = extract_branch_code(obj)?;
    let side = parse_kr_side(obj.get("sll_buy_dvsn_cd"))?;

    let ord_qty = parse_whole_u64(obj.get("ord_qty"), "ord_qty")?;
    let filled = parse_whole_u64(obj.get("tot_ccld_qty"), "tot_ccld_qty")?;
    let remaining = parse_whole_u64(obj.get("rmn_qty"), "rmn_qty")?;
    let accounted = filled
        .checked_add(remaining)
        .ok_or_else(|| "kis_qty_overflow".to_owned())?;
    if accounted > ord_qty {
        return Err("kis_qty_sum_exceeds_ord_qty".to_owned());
    }
    let cancelled_flag = parse_cncl_yn(obj.get("cncl_yn"))?;
    let status = classify_kr_daily_status(cancelled_flag, ord_qty, filled, remaining);
    let order_price = parse_optional_positive_price(obj.get("ord_unpr"), krw, "ord_unpr")?;
    let avg_fill_price = parse_optional_positive_price(obj.get("avg_prvs"), krw, "avg_prvs")?;

    let key = (
        ord_dt.to_owned(),
        odno.to_owned(),
        orgn_odno.clone(),
        pdno.to_owned(),
    );
    let row = KisDailyOrderRow {
        order_date: ord_dt.to_owned(),
        order_id: odno.to_owned(),
        original_order_id: orgn_odno,
        symbol: pdno.to_owned(),
        branch_code,
        side,
        order_qty: Qty::parse(&ord_qty.to_string())
            .map_err(|_| "kis_invalid_ord_qty".to_owned())?,
        filled_qty: Qty::parse(&filled.to_string())
            .map_err(|_| "kis_invalid_tot_ccld_qty".to_owned())?,
        remaining_qty: Qty::parse(&remaining.to_string())
            .map_err(|_| "kis_invalid_rmn_qty".to_owned())?,
        cancelled_flag,
        order_price,
        avg_fill_price,
        status,
    };
    Ok(ParsedDailyRow {
        key,
        raw: obj.clone(),
        row,
        remaining_u64: remaining,
    })
}

fn classify_kr_daily_status(
    cancelled: bool,
    ord_qty: u64,
    filled: u64,
    remaining: u64,
) -> KisOrderStatus {
    if cancelled {
        return KisOrderStatus::Cancelled;
    }
    if remaining == 0 {
        if filled == ord_qty && filled > 0 {
            return KisOrderStatus::Filled;
        }
        return KisOrderStatus::Unknown;
    }
    if filled > 0 {
        KisOrderStatus::Partial
    } else {
        KisOrderStatus::Open
    }
}

fn finalize_daily_rows(
    query: &KisDailyOrderQuery,
    rows: Vec<ParsedDailyRow>,
    pages_fetched: usize,
    observed_at: UtcInstant,
) -> Result<KisDailyOrderReconcileReport, String> {
    let mut seen: BTreeMap<DailyOrderKey, serde_json::Map<String, Value>> = BTreeMap::new();
    let mut orders = Vec::new();
    let mut open_order_count = 0usize;

    for parsed in rows {
        if let Some(existing) = seen.get(&parsed.key) {
            if existing != &parsed.raw {
                return Err("kis_daily_order_duplicate_conflict".to_owned());
            }
            continue;
        }
        seen.insert(parsed.key, parsed.raw);
        if let Some(filter_sym) = &query.symbol {
            if &parsed.row.symbol != filter_sym {
                continue;
            }
        }
        if !parsed.row.cancelled_flag && parsed.remaining_u64 > 0 {
            open_order_count += 1;
        }
        orders.push(parsed.row);
    }

    let unique_order_count = orders.len();
    Ok(KisDailyOrderReconcileReport {
        provider: Venue::Kis,
        market: Market::Kr,
        trade_date: query.trade_date.clone(),
        orders,
        pages_fetched,
        complete: true,
        unique_order_count,
        open_order_count,
        observed_at,
    })
}

fn required_trimmed_str<'a>(raw: Option<&'a Value>, field: &str) -> Result<&'a str, String> {
    let text = raw
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("kis_missing_{field}"))?;
    Ok(text)
}

fn optional_trimmed_str(raw: Option<&Value>, field: &str) -> Result<String, String> {
    match raw {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.trim().to_owned()),
        Some(Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
            Err(format!("kis_non_string_{field}"))
        }
    }
}

pub(crate) fn extract_branch_code(
    obj: &serde_json::Map<String, Value>,
) -> Result<Option<String>, String> {
    let krx = optional_trimmed_str(obj.get("krx_fwdg_ord_orgno"), "krx_fwdg_ord_orgno")?;
    if !krx.is_empty() {
        return Ok(Some(krx));
    }
    let brno = optional_trimmed_str(obj.get("ord_gno_brno"), "ord_gno_brno")?;
    if !brno.is_empty() {
        return Ok(Some(brno));
    }
    Ok(None)
}

fn parse_kr_side(raw: Option<&Value>) -> Result<Option<OrderSide>, String> {
    match raw {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => match s.trim() {
            "" => Ok(None),
            "01" => Ok(Some(OrderSide::Sell)),
            "02" => Ok(Some(OrderSide::Buy)),
            _ => Err("kis_invalid_sll_buy_dvsn_cd".to_owned()),
        },
        Some(Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
            Err("kis_non_string_sll_buy_dvsn_cd".to_owned())
        }
    }
}

fn parse_cncl_yn(raw: Option<&Value>) -> Result<bool, String> {
    let Some(val) = raw else {
        return Err("kis_missing_cncl_yn".to_owned());
    };
    match val {
        Value::Bool(b) => Ok(*b),
        Value::String(s) => match s.trim() {
            "Y" | "y" => Ok(true),
            "N" | "n" => Ok(false),
            _ => Err("kis_invalid_cncl_yn".to_owned()),
        },
        Value::Null | Value::Number(_) | Value::Array(_) | Value::Object(_) => {
            Err("kis_invalid_cncl_yn".to_owned())
        }
    }
}
