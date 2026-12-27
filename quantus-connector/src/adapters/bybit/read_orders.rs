//! Read-only Bybit V5 order status (`/v5/order/realtime` -> `/v5/order/history`) and open orders.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use serde_json::Value;

use crate::{
    adapters::bybit::{
        errors::BybitErrorKind,
        http::{validate_bybit_read_scope, BybitTransport},
        read_order_parse::{
            dedup_open_orders, parse_open_orders_page, parse_order_status_row, verify_product,
        },
        types::{
            is_valid_order_link_id, parse_bybit_symbol, product_category, BybitOrderLookup,
            BybitOrderStatusSnapshot,
        },
    },
    core::{is_safe_identifier, ConnectorError, Product, Scope},
    page::{collect_pages, Page},
};

pub(crate) const BYBIT_ORDER_REALTIME_PATH: &str = "/v5/order/realtime";
pub(crate) const BYBIT_ORDER_HISTORY_PATH: &str = "/v5/order/history";

pub(crate) async fn fetch_bybit_order_status<C: Clock + ?Sized>(
    transport: &BybitTransport,
    scope: &Scope,
    lookup: &BybitOrderLookup,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BybitOrderStatusSnapshot>, ConnectorError> {
    validate_bybit_read_scope(scope)?;
    let parsed = parse_bybit_symbol(scope.product, &lookup.symbol)?;
    let (id_param, id_value) = validate_order_lookup_id(lookup)?;
    let category = product_category(scope.product)?;
    let params = [
        ("category", category),
        ("symbol", parsed.native.as_str()),
        (id_param, id_value),
    ];
    for (idx, path) in [BYBIT_ORDER_REALTIME_PATH, BYBIT_ORDER_HISTORY_PATH]
        .iter()
        .enumerate()
    {
        let (env, observed_at) = match transport
            .signed_get(scope.mode, path, &params, clock, deadline)
            .await?
        {
            Ok(pair) => pair,
            Err(err) => {
                if idx == 0 && err.kind == BybitErrorKind::OrderNotFound {
                    continue;
                }
                return Ok(Observed::Unknown { reason: err.reason });
            }
        };
        if let Err(reason) = verify_product(&env, scope.product) {
            return Ok(Observed::Unknown { reason });
        }
        let Some(rows) = env.result.get("list").and_then(Value::as_array) else {
            return Ok(Observed::Unknown {
                reason: "bybit_order_missing_list".to_owned(),
            });
        };
        if rows.is_empty() {
            continue;
        }
        if rows.len() > 1 {
            return Ok(Observed::Unknown {
                reason: "bybit_order_ambiguous_response".to_owned(),
            });
        }
        if let Some(first) = rows.first() {
            return Ok(parse_order_status_row(
                scope.product,
                first,
                lookup,
                &parsed,
                observed_at,
            ));
        }
    }
    Ok(Observed::Unknown {
        reason: "bybit_order_not_found".to_owned(),
    })
}

pub(crate) async fn fetch_bybit_open_orders<C: Clock + ?Sized>(
    transport: &BybitTransport,
    scope: &Scope,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Vec<BybitOrderStatusSnapshot>>, ConnectorError> {
    validate_bybit_read_scope(scope)?;
    let expected_native = match symbol {
        Some(sym) => Some(parse_bybit_symbol(scope.product, sym)?.native),
        None => None,
    };
    let category = product_category(scope.product)?;
    let collected = collect_pages(transport.max_pages, |cursor| {
        fetch_open_orders_page(
            transport,
            scope,
            category,
            expected_native.as_deref(),
            cursor,
            clock,
            deadline,
        )
    })
    .await;
    let pages = match collected {
        Observed::Known(pages) => pages,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    match dedup_open_orders(pages.items) {
        Ok(orders) => Ok(Observed::Known(orders)),
        Err(reason) => Ok(Observed::Unknown { reason }),
    }
}

fn validate_order_lookup_id(
    lookup: &BybitOrderLookup,
) -> Result<(&'static str, &str), ConnectorError> {
    match (&lookup.order_id, &lookup.order_link_id) {
        (Some(ord_id), None) => {
            if !is_safe_identifier(ord_id) {
                return Err(ConnectorError::invalid_config("invalid_bybit_order_id"));
            }
            Ok(("orderId", ord_id.as_str()))
        }
        (None, Some(link_id)) => {
            if !is_valid_order_link_id(link_id) {
                return Err(ConnectorError::invalid_config(
                    "invalid_bybit_order_link_id",
                ));
            }
            Ok(("orderLinkId", link_id.as_str()))
        }
        (Some(_), Some(_)) | (None, None) => Err(ConnectorError::invalid_config(
            "bybit_order_lookup_requires_exactly_one_id",
        )),
    }
}

async fn fetch_open_orders_page<C: Clock + ?Sized>(
    transport: &BybitTransport,
    scope: &Scope,
    category: &str,
    expected_native: Option<&str>,
    cursor: Option<String>,
    clock: &C,
    deadline: Deadline,
) -> Observed<Page<BybitOrderStatusSnapshot>> {
    let mut params = vec![("category", category)];
    if let Some(native) = expected_native {
        params.push(("symbol", native));
    } else if scope.product == Product::Linear {
        params.push(("settleCoin", "USDT"));
    }
    params.push(("limit", "50"));
    if let Some(cur) = cursor.as_deref() {
        params.push(("cursor", cur));
    }
    match transport
        .signed_get(
            scope.mode,
            BYBIT_ORDER_REALTIME_PATH,
            &params,
            clock,
            deadline,
        )
        .await
    {
        Ok(Ok((env, observed_at))) => {
            parse_open_orders_page(&env, scope.product, expected_native, observed_at)
        }
        Ok(Err(err)) => Observed::Unknown { reason: err.reason },
        Err(err) => Observed::Unknown {
            reason: err.to_string(),
        },
    }
}
