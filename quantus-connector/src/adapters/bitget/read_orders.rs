//! Read-only Bitget V2/V3 order status, open orders, fills, and paginated TP/SL algo snapshots.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::bitget::{
        auth::unix_millis,
        http::{validate_bitget_read_scope, BitgetApiVersion, BitgetTransport, UtaGetRoute},
        read_order_parse::{
            dedup_open_orders, parse_algo_orders_page, parse_my_trades_v2_page,
            parse_my_trades_v3_page, parse_open_orders_v2, parse_open_orders_v3,
            parse_order_status_v2, parse_order_status_v3,
        },
        types::{
            bitget_is_valid_client_oid, parse_bitget_symbol, uta_category, BitgetAlgoOrderSnapshot,
            BitgetMyTradesQuery, BitgetOrderLookup, BitgetOrderStatusSnapshot, BitgetTradeFill,
            ParsedBitgetSymbol,
        },
    },
    core::{is_safe_identifier, ConnectorError, Product, Scope},
    page::{collect_pages, CollectedPages, Page},
};

pub(crate) const BITGET_SPOT_ORDER_INFO_PATH: &str = "/api/v2/spot/trade/orderInfo";
pub(crate) const BITGET_MIX_ORDER_DETAIL_PATH: &str = "/api/v2/mix/order/detail";
pub(crate) const BITGET_SPOT_OPEN_ORDERS_PATH: &str = "/api/v2/spot/trade/unfilled-orders";
pub(crate) const BITGET_MIX_OPEN_ORDERS_PATH: &str = "/api/v2/mix/order/orders-pending";
pub(crate) const BITGET_SPOT_FILLS_PATH: &str = "/api/v2/spot/trade/fills";
pub(crate) const BITGET_MIX_FILLS_PATH: &str = "/api/v2/mix/order/fills";
pub(crate) const BITGET_MIX_PLAN_PENDING_PATH: &str = "/api/v2/mix/order/orders-plan-pending";
pub(crate) const BITGET_UTA_ORDER_INFO_PATH: &str = "/api/v3/trade/order-info";
pub(crate) const BITGET_UTA_OPEN_ORDERS_PATH: &str = "/api/v3/trade/unfilled-orders";
pub(crate) const BITGET_UTA_FILLS_PATH: &str = "/api/v3/trade/fills";

const THIRTY_DAYS_MS: i64 = 30 * 86_400_000;

fn validate_order_lookup(
    lookup: &BitgetOrderLookup,
) -> Result<(&'static str, &str), ConnectorError> {
    match (lookup.order_id.as_deref(), lookup.client_oid.as_deref()) {
        (Some(oid), None) => {
            if !is_safe_identifier(oid) {
                return Err(ConnectorError::invalid_config("invalid_bitget_order_id"));
            }
            Ok(("orderId", oid))
        }
        (None, Some(cid)) => {
            if !bitget_is_valid_client_oid(cid) {
                return Err(ConnectorError::invalid_config("invalid_bitget_client_oid"));
            }
            Ok(("clientOid", cid))
        }
        (Some(_), Some(_)) | (None, None) => Err(ConnectorError::invalid_config(
            "bitget_lookup_requires_exactly_one_id",
        )),
    }
}

pub(crate) async fn fetch_bitget_order_status<C: Clock + ?Sized>(
    transport: &BitgetTransport,
    scope: &Scope,
    lookup: &BitgetOrderLookup,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BitgetOrderStatusSnapshot>, ConnectorError> {
    validate_bitget_read_scope(scope)?;
    let parsed = parse_bitget_symbol(scope.product, transport.demo, &lookup.symbol)?;
    let (id_key, id_val) = validate_order_lookup(lookup)?;
    let (v2_path, v2_params): (&str, Vec<(&str, &str)>) = match scope.product {
        // Bitget spot orderInfo accepts no symbol parameter.
        Product::Spot => (BITGET_SPOT_ORDER_INFO_PATH, vec![(id_key, id_val)]),
        Product::Linear => (
            BITGET_MIX_ORDER_DETAIL_PATH,
            vec![
                ("productType", transport.product_type()),
                ("symbol", &parsed.native),
                (id_key, id_val),
            ],
        ),
        Product::Future | Product::Option => {
            return Err(ConnectorError::unsupported("unsupported_bitget_product"));
        }
    };
    let v3_params = [(id_key, id_val)];
    let (version, env, observed_at) = match transport
        .signed_get_with_uta(
            scope.mode,
            &UtaGetRoute {
                v2_path,
                v2_params: &v2_params,
                v3_path: BITGET_UTA_ORDER_INFO_PATH,
                v3_params: &v3_params,
            },
            clock,
            deadline,
        )
        .await?
    {
        Ok(triple) => triple,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(match version {
        BitgetApiVersion::ClassicV2 => parse_order_status_v2(
            &env,
            scope.product,
            transport.demo,
            lookup,
            &parsed,
            observed_at,
        ),
        BitgetApiVersion::UnifiedV3 => {
            parse_order_status_v3(&env, scope.product, lookup, &parsed, observed_at)
        }
    })
}

pub(crate) async fn fetch_bitget_open_orders<C: Clock + ?Sized>(
    transport: &BitgetTransport,
    scope: &Scope,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Vec<BitgetOrderStatusSnapshot>>, ConnectorError> {
    validate_bitget_read_scope(scope)?;
    let filter_native = match symbol {
        Some(sym) => Some(parse_bitget_symbol(scope.product, transport.demo, sym)?.native),
        None => None,
    };
    let (v2_path, mut v2_params): (&str, Vec<(&str, &str)>) = match scope.product {
        Product::Spot => (BITGET_SPOT_OPEN_ORDERS_PATH, Vec::new()),
        Product::Linear => (
            BITGET_MIX_OPEN_ORDERS_PATH,
            vec![("productType", transport.product_type())],
        ),
        Product::Future | Product::Option => {
            return Err(ConnectorError::unsupported("unsupported_bitget_product"));
        }
    };
    let mut v3_params = vec![("category", uta_category(scope.product)?)];
    if let Some(native) = filter_native.as_deref() {
        v2_params.push(("symbol", native));
        v3_params.push(("symbol", native));
    }
    let (version, env, observed_at) = match transport
        .signed_get_with_uta(
            scope.mode,
            &UtaGetRoute {
                v2_path,
                v2_params: &v2_params,
                v3_path: BITGET_UTA_OPEN_ORDERS_PATH,
                v3_params: &v3_params,
            },
            clock,
            deadline,
        )
        .await?
    {
        Ok(triple) => triple,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    let raw = match version {
        BitgetApiVersion::ClassicV2 => parse_open_orders_v2(
            &env,
            scope.product,
            transport.demo,
            filter_native.as_deref(),
            observed_at,
        ),
        BitgetApiVersion::UnifiedV3 => {
            parse_open_orders_v3(&env, scope.product, filter_native.as_deref(), observed_at)
        }
    };
    match raw {
        Observed::Known(items) => match dedup_open_orders(items) {
            Ok(deduped) => Ok(Observed::Known(deduped)),
            Err(reason) => Ok(Observed::Unknown { reason }),
        },
        Observed::Unknown { reason } => Ok(Observed::Unknown { reason }),
    }
}

pub(crate) async fn fetch_bitget_my_trades<C: Clock + ?Sized>(
    transport: &BitgetTransport,
    scope: &Scope,
    query: &BitgetMyTradesQuery,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Vec<BitgetTradeFill>>, ConnectorError> {
    let parsed = validate_my_trades_query(transport, scope, query)?;
    let end_str = compute_uta_fills_end_time(query.since_ms, clock)?;
    let req = FillsPageReq {
        parsed: &parsed,
        query,
        end_str: end_str.as_deref(),
        cursor: None,
    };
    let page = fetch_my_trades_page(transport, scope, &req, clock, deadline).await?;
    Ok(match page {
        Observed::Known(p) => Observed::Known(p.items),
        Observed::Unknown { reason } => Observed::Unknown { reason },
    })
}

pub(crate) async fn fetch_bitget_my_trades_paginated<C: Clock + ?Sized>(
    transport: &BitgetTransport,
    scope: &Scope,
    query: &BitgetMyTradesQuery,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<CollectedPages<BitgetTradeFill>>, ConnectorError> {
    let parsed = validate_my_trades_query(transport, scope, query)?;
    let end_str = compute_uta_fills_end_time(query.since_ms, clock)?;
    let parsed_ref = &parsed;
    let end_ref = end_str.as_deref();
    Ok(collect_pages(transport.max_pages, |cursor| async move {
        let req = FillsPageReq {
            parsed: parsed_ref,
            query,
            end_str: end_ref,
            cursor: cursor.as_deref(),
        };
        match fetch_my_trades_page(transport, scope, &req, clock, deadline).await {
            Ok(obs) => obs,
            Err(err) => Observed::Unknown {
                reason: err.to_string(),
            },
        }
    })
    .await)
}

fn validate_my_trades_query(
    transport: &BitgetTransport,
    scope: &Scope,
    query: &BitgetMyTradesQuery,
) -> Result<ParsedBitgetSymbol, ConnectorError> {
    validate_bitget_read_scope(scope)?;
    if let Some(oid) = query.order_id.as_deref() {
        if !is_safe_identifier(oid) {
            return Err(ConnectorError::invalid_config("invalid_bitget_order_id"));
        }
    }
    if query.limit == Some(0) {
        return Err(ConnectorError::invalid_config("invalid_bitget_fills_limit"));
    }
    parse_bitget_symbol(scope.product, transport.demo, &query.symbol)
}

struct FillsPageReq<'a> {
    parsed: &'a ParsedBitgetSymbol,
    query: &'a BitgetMyTradesQuery,
    end_str: Option<&'a str>,
    cursor: Option<&'a str>,
}

async fn fetch_my_trades_page<C: Clock + ?Sized>(
    transport: &BitgetTransport,
    scope: &Scope,
    req: &FillsPageReq<'_>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Page<BitgetTradeFill>>, ConnectorError> {
    let since_str = req.query.since_ms.map(|s| s.to_string());
    let limit_str = req.query.limit.map(|l| l.to_string());
    let page_limit = usize::from(req.query.limit.unwrap_or(100).clamp(1, 100));
    let (v2_path, mut v2_params): (&str, Vec<(&str, &str)>) = match scope.product {
        Product::Spot => (BITGET_SPOT_FILLS_PATH, vec![("symbol", &req.parsed.native)]),
        Product::Linear => (
            BITGET_MIX_FILLS_PATH,
            vec![
                ("productType", transport.product_type()),
                ("symbol", &req.parsed.native),
            ],
        ),
        Product::Future | Product::Option => {
            return Err(ConnectorError::unsupported("unsupported_bitget_product"));
        }
    };
    let mut v3_params = vec![("category", uta_category(scope.product)?)];
    if let Some(oid) = req.query.order_id.as_deref() {
        v2_params.push(("orderId", oid));
        v3_params.push(("orderId", oid));
    }
    if let Some(s) = since_str.as_deref() {
        v2_params.push(("startTime", s));
        v3_params.push(("startTime", s));
        if let Some(e) = req.end_str {
            v3_params.push(("endTime", e));
        }
    }
    if let Some(l) = limit_str.as_deref() {
        v2_params.push(("limit", l));
        v3_params.push(("limit", l));
    }
    if let Some(cur) = req.cursor {
        v2_params.push(("idLessThan", cur));
        v3_params.push(("cursor", cur));
    }
    let (version, env, observed_at) = match transport
        .signed_get_with_uta(
            scope.mode,
            &UtaGetRoute {
                v2_path,
                v2_params: &v2_params,
                v3_path: BITGET_UTA_FILLS_PATH,
                v3_params: &v3_params,
            },
            clock,
            deadline,
        )
        .await?
    {
        Ok(triple) => triple,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(match version {
        BitgetApiVersion::ClassicV2 => {
            parse_my_trades_v2_page(&env, scope.product, req.parsed, page_limit, observed_at)
        }
        BitgetApiVersion::UnifiedV3 => {
            parse_my_trades_v3_page(&env, scope.product, req.parsed, page_limit, observed_at)
        }
    })
}

fn compute_uta_fills_end_time<C: Clock + ?Sized>(
    since_ms: Option<i64>,
    clock: &C,
) -> Result<Option<String>, ConnectorError> {
    let Some(since) = since_ms else {
        return Ok(None);
    };
    if since < 0 {
        return Err(ConnectorError::invalid_config("invalid_bitget_since_ms"));
    }
    let now_ms = i64::try_from(unix_millis(
        clock.now().map_err(|_| ConnectorError::ClockFailure)?,
    )?)
    .map_err(|_| ConnectorError::ClockFailure)?;
    // UTA v3 fills enforces `endTime - startTime <= 30 days`.
    let capped = since.saturating_add(THIRTY_DAYS_MS).min(now_ms).max(since);
    Ok(Some(capped.to_string()))
}

pub(crate) async fn fetch_bitget_attached_algo_orders<C: Clock + ?Sized>(
    transport: &BitgetTransport,
    scope: &Scope,
    symbol: &str,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Vec<BitgetAlgoOrderSnapshot>>, ConnectorError> {
    validate_bitget_read_scope(scope)?;
    if scope.product != Product::Linear {
        return Err(ConnectorError::unsupported(
            "bitget_attached_exits_require_linear",
        ));
    }
    if transport.is_uta() {
        return Err(ConnectorError::unsupported(
            "bitget_uta_attached_exits_unsupported",
        ));
    }
    let parsed = parse_bitget_symbol(Product::Linear, transport.demo, symbol)?;
    let collected = collect_pages(transport.max_pages, |cursor| {
        fetch_algo_page(transport, scope, &parsed, cursor, clock, deadline)
    })
    .await;
    Ok(match collected {
        Observed::Known(pages) => Observed::Known(pages.items),
        Observed::Unknown { reason } => Observed::Unknown { reason },
    })
}

async fn fetch_algo_page<C: Clock + ?Sized>(
    transport: &BitgetTransport,
    scope: &Scope,
    parsed: &ParsedBitgetSymbol,
    cursor: Option<String>,
    clock: &C,
    deadline: Deadline,
) -> Observed<Page<BitgetAlgoOrderSnapshot>> {
    let mut params = vec![
        ("productType", transport.product_type()),
        ("symbol", parsed.native.as_str()),
        ("planType", "profit_loss"),
        ("limit", "100"),
    ];
    if let Some(cur) = cursor.as_deref() {
        params.push(("idLessThan", cur));
    }
    match transport
        .signed_get(
            scope.mode,
            BITGET_MIX_PLAN_PENDING_PATH,
            &params,
            clock,
            deadline,
        )
        .await
    {
        Ok(Ok((env, observed_at))) => parse_algo_orders_page(&env, parsed, observed_at),
        Ok(Err(err)) => Observed::Unknown { reason: err.reason },
        Err(err) => Observed::Unknown {
            reason: err.to_string(),
        },
    }
}
