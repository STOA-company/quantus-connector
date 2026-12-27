//! NH paginated KR (`dailyOrderExecution`) and US (`unexecuted`) order fetchers.
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed,
};
use serde::Serialize;

use crate::{
    adapters::nh::{
        calendar::{is_valid_yyyymmdd, kst_today_yyyymmdd, us_eastern_today_yyyymmdd},
        env::validate_nh_read_scope,
        http::NhTransport,
        json::{NhJson, NhJsonObject},
        read_orders_parse::{parse_kr_order_rows, parse_us_order_rows},
        read_parse::normalize_input_symbol,
        types::NhOrdersSnapshot,
    },
    core::{ConnectorError, Market, Scope, Venue},
};

const KR_DAILY_ORDERS_PATH: &str = "/krstock/inquiry/v1/dailyOrderExecution";
const US_UNEXECUTED_PATH: &str = "/gbstock/inquiry/v1/unexecuted";

#[derive(Serialize)]
struct KrDailyOrdersInput<'a> {
    orr_dt: &'a str,
    act_no: &'a str,
    ost_cns_dit: &'static str,
    orr_mkt_cd: &'static str,
}

#[derive(Serialize)]
struct UsUnexecutedInput<'a> {
    orr_dt: &'a str,
    act_no: &'a str,
    oss_sby_dit_cd: &'static str,
    sot_dit: &'static str,
    ost_cns_dit: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    iem_cd: Option<&'a str>,
}

/// Queries paginated NH KR daily orders or US unexecuted/filled orders.
pub(crate) async fn orders<C: Clock + ?Sized>(
    transport: &NhTransport,
    scope: &Scope,
    symbol: Option<&str>,
    trade_date: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<NhOrdersSnapshot>, ConnectorError> {
    validate_nh_read_scope(scope, transport.allow_overseas)?;
    if let Err(reason) = transport.check_account_ref(scope) {
        return Ok(Observed::Unknown { reason });
    }
    let filter_sym = match symbol {
        Some(raw) => Some(
            normalize_input_symbol(scope.market, raw)
                .ok_or_else(|| ConnectorError::unsupported("nh_invalid_symbol"))?,
        ),
        None => None,
    };
    if let Some(dt) = trade_date {
        if !is_valid_yyyymmdd(dt) {
            return Err(ConnectorError::invalid_config("nh_invalid_trade_date"));
        }
    }
    match scope.market {
        Market::Kr => {
            let (rows, pages_fetched, observed_at) =
                match fetch_kr_daily_rows(transport, trade_date, clock, deadline, false).await? {
                    Observed::Known(t) => t,
                    Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
                };
            match parse_kr_order_rows(&rows, filter_sym.as_deref()) {
                Ok(parsed) => Ok(Observed::Known(NhOrdersSnapshot {
                    provider: Venue::Nh,
                    market: Market::Kr,
                    orders: parsed,
                    pages_fetched,
                    observed_at,
                })),
                Err(reason) => Ok(Observed::Unknown { reason }),
            }
        }
        Market::Us => {
            let (rows, pages_fetched, observed_at) = match fetch_us_unexecuted_rows(
                transport,
                filter_sym.as_deref(),
                trade_date,
                clock,
                deadline,
            )
            .await?
            {
                Observed::Known(t) => t,
                Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
            };
            match parse_us_order_rows(&rows, filter_sym.as_deref()) {
                Ok(parsed) => Ok(Observed::Known(NhOrdersSnapshot {
                    provider: Venue::Nh,
                    market: Market::Us,
                    orders: parsed,
                    pages_fetched,
                    observed_at,
                })),
                Err(reason) => Ok(Observed::Unknown { reason }),
            }
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

pub(crate) async fn fetch_kr_daily_rows<C: Clock + ?Sized>(
    transport: &NhTransport,
    trade_date: Option<&str>,
    clock: &C,
    deadline: Deadline,
    require_explicit_end: bool,
) -> Result<Observed<(Vec<NhJsonObject>, usize, UtcInstant)>, ConnectorError> {
    let orr_dt = match trade_date {
        Some(dt) => dt.to_owned(),
        None => {
            let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
            kst_today_yyyymmdd(now).ok_or(ConnectorError::ClockFailure)?
        }
    };
    let input = KrDailyOrdersInput {
        orr_dt: &orr_dt,
        act_no: transport.account_no(),
        ost_cns_dit: "0",
        orr_mkt_cd: "00",
    };
    let collected = match transport
        .collect_pages_checked(
            false,
            KR_DAILY_ORDERS_PATH,
            &input,
            clock,
            deadline,
            require_explicit_end,
        )
        .await
    {
        Observed::Known(c) => c,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let mut rows = Vec::new();
    for (page, rsp_cd) in &collected.items {
        if let (Some(o0), Some(o1)) = (page.get("Output_0"), page.get("Output_1")) {
            if o0 != o1 {
                return Ok(Observed::Unknown {
                    reason: "nh_kr_daily_output_block_conflict".to_owned(),
                });
            }
        }
        let block = page.get("Output_0").or_else(|| page.get("Output_1"));
        let slice = match block {
            Some(NhJson::Array(arr)) => arr.as_slice(),
            None | Some(NhJson::Null) if rsp_cd == "13578" => &[],
            _ => {
                return Ok(Observed::Unknown {
                    reason: "nh_kr_daily_rows_missing_or_invalid".to_owned(),
                });
            }
        };
        for item in slice {
            let Some(obj) = item.as_object() else {
                return Ok(Observed::Unknown {
                    reason: "nh_kr_daily_row_not_object".to_owned(),
                });
            };
            rows.push(obj.clone());
        }
    }
    Ok(Observed::Known((
        rows,
        collected.pages_fetched,
        collected.last_observed_at,
    )))
}

pub(crate) async fn fetch_us_unexecuted_rows<C: Clock + ?Sized>(
    transport: &NhTransport,
    symbol: Option<&str>,
    trade_date: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<(Vec<NhJsonObject>, usize, UtcInstant)>, ConnectorError> {
    let orr_dt = match trade_date {
        Some(dt) => dt.to_owned(),
        None => {
            let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
            us_eastern_today_yyyymmdd(now).ok_or(ConnectorError::ClockFailure)?
        }
    };
    let input = UsUnexecutedInput {
        orr_dt: &orr_dt,
        act_no: transport.account_no(),
        oss_sby_dit_cd: "0",
        sot_dit: "0",
        ost_cns_dit: "0",
        iem_cd: symbol,
    };
    let collected = match transport
        .collect_paginated_pages(false, US_UNEXECUTED_PATH, &input, clock, deadline)
        .await
    {
        Observed::Known(c) => c,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let mut rows = Vec::new();
    for (page, rsp_cd) in &collected.items {
        let slice = match page.get("Output_0") {
            Some(NhJson::Array(arr)) => arr.as_slice(),
            None | Some(NhJson::Null) if rsp_cd == "13578" => &[],
            _ => {
                return Ok(Observed::Unknown {
                    reason: "nh_us_orders_missing_or_invalid".to_owned(),
                });
            }
        };
        for item in slice {
            let Some(obj) = item.as_object() else {
                return Ok(Observed::Unknown {
                    reason: "nh_us_order_row_not_object".to_owned(),
                });
            };
            rows.push(obj.clone());
        }
    }
    Ok(Observed::Known((
        rows,
        collected.pages_fetched,
        collected.last_observed_at,
    )))
}
