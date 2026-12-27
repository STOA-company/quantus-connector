//! Read-only Meritz KR/US order history fetching and single-order status lookup (0 writes).
use std::collections::BTreeMap;

use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed,
};
use rust_decimal::Decimal;

use crate::{
    adapters::meritz::{
        auth::kst_date_offset_yyyymmdd,
        env::validate_meritz_read_scope,
        http::MeritzTransport,
        parse::{currency_for_market, normalize_input_symbol, parse_meritz_order_no_str},
        read_orders_eval::{evaluate_kr_order_rows, evaluate_us_order_rows},
        types::{MeritzOrderLookup, MeritzOrderRow},
    },
    core::{ConnectorError, Market, Scope},
};

#[derive(Debug, Clone)]
pub(crate) struct EvaluatedMeritzOrder {
    pub(crate) order_no_u64: u64,
    pub(crate) row: MeritzOrderRow,
    pub(crate) quantity: Decimal,
    pub(crate) remaining: Option<Decimal>,
    pub(crate) confirmed_cancels: BTreeMap<String, Decimal>,
}

pub(crate) struct EvaluatedMeritzOrderList {
    pub(crate) orders: Vec<EvaluatedMeritzOrder>,
    pub(crate) pages_fetched: usize,
    pub(crate) observed_at: UtcInstant,
}

pub(crate) async fn fetch_kr_order_evals<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<EvaluatedMeritzOrderList>, ConnectorError> {
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let today = kst_date_offset_yyyymmdd(now, 0);
    let mut params = vec![
        ("oder_date", today),
        ("deal_cls_code", "0".to_owned()),
        ("cntg_cls_code", "0".to_owned()),
        ("sort_stnd_code", "2".to_owned()),
    ];
    if let Some(code) = symbol {
        params.push(("iscd", format!("A{code}")));
    }
    let paged = match transport
        .collect_paged_rows("/trading/v1/orders/history", &params, None, clock, deadline)
        .await
    {
        Observed::Known(p) => p,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let krw = currency_for_market(Market::Kr).map_err(ConnectorError::invalid_config)?;
    match evaluate_kr_order_rows(&paged.rows, &krw) {
        Ok(orders) => Ok(Observed::Known(EvaluatedMeritzOrderList {
            orders,
            pages_fetched: paged.pages_fetched,
            observed_at: paged.last_observed_at,
        })),
        Err(reason) => Ok(Observed::Unknown { reason }),
    }
}

pub(crate) async fn fetch_us_order_evals<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    symbol_filter: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<EvaluatedMeritzOrderList>, ConnectorError> {
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let params = us_history_query_params(now);
    let paged = match transport
        .collect_paged_rows(
            "/trading/v1/overseas/orders/history",
            &params,
            None,
            clock,
            deadline,
        )
        .await
    {
        Observed::Known(p) => p,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let usd = currency_for_market(Market::Us).map_err(ConnectorError::invalid_config)?;
    match evaluate_us_order_rows(&paged.rows, &usd) {
        Ok(mut orders) => {
            if let Some(sym) = symbol_filter {
                orders.retain(|entry| entry.row.symbol == sym);
            }
            Ok(Observed::Known(EvaluatedMeritzOrderList {
                orders,
                pages_fetched: paged.pages_fetched,
                observed_at: paged.last_observed_at,
            }))
        }
        Err(reason) => Ok(Observed::Unknown { reason }),
    }
}

/// Queries a single KR or US order status across all history pages; absent/ambiguous => `Unknown`.
pub(crate) async fn fetch_order_status<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    scope: &Scope,
    lookup: &MeritzOrderLookup,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<MeritzOrderRow>, ConnectorError> {
    validate_meritz_read_scope(scope, transport.allow_overseas)?;
    if let Err(reason) = transport.check_bound_account(scope) {
        return Ok(Observed::Unknown { reason });
    }
    let (target_no, _) = parse_meritz_order_no_str(&lookup.order_id)
        .ok_or_else(|| ConnectorError::invalid_config("meritz_invalid_order_no"))?;
    let norm_symbol = normalize_input_symbol(scope.market, &lookup.symbol)
        .ok_or_else(|| ConnectorError::unsupported("meritz_invalid_symbol"))?;
    let list = match scope.market {
        Market::Kr => fetch_kr_order_evals(transport, Some(&norm_symbol), clock, deadline).await?,
        Market::Us => fetch_us_order_evals(transport, Some(&norm_symbol), clock, deadline).await?,
        Market::Crypto => return Err(ConnectorError::unsupported("unsupported_market")),
    };
    let evals = match list {
        Observed::Known(l) => l,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let matching: Vec<&EvaluatedMeritzOrder> = evals
        .orders
        .iter()
        .filter(|e| e.order_no_u64 == target_no && e.row.symbol == norm_symbol)
        .collect();
    match matching.as_slice() {
        [single] => Ok(Observed::Known(single.row.clone())),
        [] => Ok(Observed::Unknown {
            reason: "meritz_order_not_found".to_owned(),
        }),
        _ => Ok(Observed::Unknown {
            reason: "meritz_ambiguous_order".to_owned(),
        }),
    }
}

fn us_history_query_params(now: UtcInstant) -> Vec<(&'static str, String)> {
    vec![
        ("oder_sta_date", kst_date_offset_yyyymmdd(now, -3)),
        ("oder_fin_date", kst_date_offset_yyyymmdd(now, 1)),
        ("seln_byov_clcd", "0".to_owned()),
        ("cntg_cls_code", "0".to_owned()),
    ]
}
