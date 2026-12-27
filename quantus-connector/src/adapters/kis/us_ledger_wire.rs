//! KIS US mock ledger (`GET inquire-ccnl`, `VTTS3035R`) pagination, parsing, and deduplication.
use std::collections::BTreeMap;

use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Currency, Observed, Qty,
};
use serde_json::Value;

use crate::{
    adapters::kis::{
        daily_orders::extract_branch_code,
        us_ledger::{KisUsLedgerWindow, KisUsOrderRow},
        wire::{
            decode_cursor_pair, encode_cursor_pair, parse_kis_envelope, parse_kis_tr_cont,
            parse_optional_positive_price, parse_whole_u64, percent_encode_query_value,
            us_eastern_ledger_window, validate_yyyymmdd, KisTransport,
        },
        KisOrderStatus,
    },
    core::ConnectorError,
    page::{collect_pages, Page},
};

const US_LEDGER_PATH: &str = "/uapi/overseas-stock/v1/trading/inquire-ccnl";
const US_LEDGER_MOCK_TR_ID: &str = "VTTS3035R";

type UsLedgerKey = (String, String, String, String, String);

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RawUsLedgerRow {
    pub(crate) key: UsLedgerKey,
    pub(crate) raw: serde_json::Map<String, Value>,
    pub(crate) row: KisUsOrderRow,
    pub(crate) remaining_u64: u64,
}

pub(crate) struct CollectedUsLedger {
    pub(crate) rows: Vec<RawUsLedgerRow>,
    pub(crate) pages_fetched: usize,
    pub(crate) observed_at: UtcInstant,
}

pub(crate) async fn fetch_us_mock_ledger<C: Clock + ?Sized>(
    transport: &KisTransport,
    window: Option<&KisUsLedgerWindow>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<CollectedUsLedger>, ConnectorError> {
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let resolved_window = resolve_window(window, now)?;
    if let Err(reason) = transport.check_token_valid(now) {
        return Ok(Observed::Unknown { reason });
    }
    let usd = Currency::new("USD").map_err(|_| ConnectorError::invalid_config("invalid_usd"))?;

    let collected = collect_pages(transport.max_pages, |cursor| {
        fetch_us_ledger_page(transport, &resolved_window, cursor, &usd, clock, deadline)
    })
    .await;

    let pages = match collected {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };

    match dedup_us_ledger_rows(pages.items) {
        Ok(rows) => Ok(Observed::Known(CollectedUsLedger {
            rows,
            pages_fetched: pages.pages_fetched,
            observed_at: pages.last_observed_at,
        })),
        Err(reason) => Ok(Observed::Unknown { reason }),
    }
}

fn resolve_window(
    window: Option<&KisUsLedgerWindow>,
    now: UtcInstant,
) -> Result<KisUsLedgerWindow, ConnectorError> {
    match window {
        Some(w) => {
            if !validate_yyyymmdd(&w.start_date) || !validate_yyyymmdd(&w.end_date) {
                return Err(ConnectorError::invalid_config(
                    "invalid_kis_us_ledger_window",
                ));
            }
            if w.start_date > w.end_date {
                return Err(ConnectorError::invalid_config(
                    "kis_us_ledger_window_inverted",
                ));
            }
            Ok(w.clone())
        }
        None => {
            let (start_date, end_date) = us_eastern_ledger_window(now);
            Ok(KisUsLedgerWindow {
                start_date,
                end_date,
            })
        }
    }
}

async fn fetch_us_ledger_page<C: Clock + ?Sized>(
    transport: &KisTransport,
    window: &KisUsLedgerWindow,
    cursor: Option<String>,
    usd: &Currency,
    clock: &C,
    deadline: Deadline,
) -> Observed<Page<RawUsLedgerRow>> {
    let (tr_cont_req, nk200, fk200) = match cursor {
        None => ("", String::new(), String::new()),
        Some(raw) => match decode_cursor_pair(&raw) {
            Some((nk, fk)) => ("N", nk, fk),
            None => {
                return Observed::Unknown {
                    reason: "kis_invalid_cursor_state".to_owned(),
                };
            }
        },
    };
    let target = build_us_ledger_target(transport, window, &nk200, &fk200);
    let resp = match transport
        .send_get(&target, US_LEDGER_MOCK_TR_ID, Some(tr_cont_req), deadline)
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
    let Some(rows_val) = envelope.get("output").and_then(Value::as_array) else {
        return Observed::Unknown {
            reason: "kis_us_ledger_missing_output".to_owned(),
        };
    };
    let mut parsed = Vec::with_capacity(rows_val.len());
    for raw_row in rows_val {
        match parse_us_ledger_row(raw_row, usd) {
            Ok(row) => parsed.push(row),
            Err(reason) => return Observed::Unknown { reason },
        }
    }
    let next_cursor = match extract_next_us_cursor(&envelope, has_more) {
        Ok(next) => next,
        Err(reason) => return Observed::Unknown { reason },
    };
    let Ok(observed_at) = clock.now() else {
        return Observed::Unknown {
            reason: "kis_clock_failure".to_owned(),
        };
    };
    Observed::Known(Page {
        items: parsed,
        end: !has_more,
        next_cursor,
        observed_at,
    })
}

fn extract_next_us_cursor(
    envelope: &serde_json::Map<String, Value>,
    has_more: bool,
) -> Result<Option<String>, String> {
    if !has_more {
        return Ok(None);
    }
    let next_nk = envelope
        .get("ctx_area_nk200")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let next_fk = envelope
        .get("ctx_area_fk200")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    encode_cursor_pair(next_nk, next_fk)
        .map(Some)
        .ok_or_else(|| "kis_missing_continuation_cursor".to_owned())
}

fn build_us_ledger_target(
    transport: &KisTransport,
    window: &KisUsLedgerWindow,
    nk200: &str,
    fk200: &str,
) -> String {
    let nk_enc = percent_encode_query_value(nk200);
    let fk_enc = percent_encode_query_value(fk200);
    format!(
        "{US_LEDGER_PATH}?CANO={}&ACNT_PRDT_CD={}&PDNO=&ORD_STRT_DT={}&ORD_END_DT={}&SLL_BUY_DVSN=00&CCLD_NCCS_DVSN=00&OVRS_EXCG_CD=&SORT_SQN=DS&ORD_DT=&ORD_GNO_BRNO=&ODNO=&CTX_AREA_NK200={nk_enc}&CTX_AREA_FK200={fk_enc}",
        transport.account.cano,
        transport.account.acnt_prdt_cd,
        window.start_date,
        window.end_date,
    )
}

fn parse_us_ledger_row(raw: &Value, usd: &Currency) -> Result<RawUsLedgerRow, String> {
    let obj = raw
        .as_object()
        .ok_or_else(|| "kis_us_ledger_non_object_row".to_owned())?;
    let odno = obj
        .get("odno")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "kis_us_missing_odno".to_owned())?;
    let pdno = obj
        .get("pdno")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "kis_us_missing_pdno".to_owned())?;
    let rvse_cncl = opt_str(obj.get("rvse_cncl_dvsn"), "rvse_cncl_dvsn")?;
    let ord_dt = opt_str(obj.get("ord_dt"), "ord_dt")?;
    let ord_tmd = opt_str(obj.get("ord_tmd"), "ord_tmd")?;
    let orgn_odno = opt_str(obj.get("orgn_odno"), "orgn_odno")?;
    let exchange_code = opt_str(obj.get("ovrs_excg_cd"), "ovrs_excg_cd")?;
    let branch_code = extract_branch_code(obj)?;

    let ord_qty = parse_whole_u64(obj.get("ft_ord_qty"), "ft_ord_qty")?;
    let filled = parse_whole_u64(obj.get("ft_ccld_qty"), "ft_ccld_qty")?;
    let remaining = parse_whole_u64(obj.get("nccs_qty"), "nccs_qty")?;
    let accounted = filled
        .checked_add(remaining)
        .ok_or_else(|| "kis_us_qty_overflow".to_owned())?;
    if accounted > ord_qty {
        return Err("kis_us_ledger_qty_exceeds_ord_qty".to_owned());
    }

    let status = classify_us_mock_status(&rvse_cncl, ord_qty, filled, remaining);
    let fill_price = if filled > 0 {
        parse_optional_positive_price(obj.get("ft_ccld_unpr3"), usd, "ft_ccld_unpr3")?
    } else {
        None
    };
    let key = (
        odno.to_owned(),
        rvse_cncl.clone(),
        ord_dt.clone(),
        ord_tmd.clone(),
        orgn_odno.clone(),
    );
    let row = KisUsOrderRow {
        order_id: odno.to_owned(),
        original_order_id: orgn_odno,
        symbol: pdno.to_owned(),
        order_date: (!ord_dt.is_empty()).then_some(ord_dt),
        order_time: ord_tmd,
        branch_code,
        exchange_code,
        rvse_cncl_dvsn: rvse_cncl,
        order_qty: Qty::parse(&ord_qty.to_string())
            .map_err(|_| "kis_us_invalid_ft_ord_qty".to_owned())?,
        filled_qty: Qty::parse(&filled.to_string())
            .map_err(|_| "kis_us_invalid_ft_ccld_qty".to_owned())?,
        remaining_qty: Qty::parse(&remaining.to_string())
            .map_err(|_| "kis_us_invalid_nccs_qty".to_owned())?,
        fill_price,
        status,
    };
    Ok(RawUsLedgerRow {
        key,
        raw: obj.clone(),
        row,
        remaining_u64: remaining,
    })
}

fn classify_us_mock_status(
    rvse_cncl_dvsn: &str,
    ord_qty: u64,
    filled: u64,
    remaining: u64,
) -> KisOrderStatus {
    if rvse_cncl_dvsn == "02" {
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

fn dedup_us_ledger_rows(rows: Vec<RawUsLedgerRow>) -> Result<Vec<RawUsLedgerRow>, String> {
    let mut seen: BTreeMap<UsLedgerKey, serde_json::Map<String, Value>> = BTreeMap::new();
    let mut unique = Vec::new();
    for entry in rows {
        if let Some(existing) = seen.get(&entry.key) {
            if existing != &entry.raw {
                return Err("kis_us_ledger_duplicate_conflict".to_owned());
            }
            continue;
        }
        seen.insert(entry.key.clone(), entry.raw.clone());
        unique.push(entry);
    }
    Ok(unique)
}

fn opt_str(raw: Option<&Value>, field: &str) -> Result<String, String> {
    match raw {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) => Ok(s.trim().to_owned()),
        Some(Value::Bool(_) | Value::Number(_) | Value::Array(_) | Value::Object(_)) => {
            Err(format!("kis_us_non_string_{field}"))
        }
    }
}
