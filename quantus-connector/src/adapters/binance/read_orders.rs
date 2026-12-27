//! Read-only Binance order, trade fill, and conditional protective algo-order queries.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::binance::{
        env::validate_binance_read_scope,
        http::BinanceTransport,
        read::product_path,
        read_order_parse::{parse_open_orders_array, parse_order_status_row},
        read_trade_parse::{parse_my_trades_array, parse_open_algo_orders_array},
        read_types::{
            BinanceAlgoOrderSnapshot, BinanceMyTradesQuery, BinanceOrderLookup,
            BinanceOrderStatusSnapshot, BinanceTradeFill,
        },
        types::{binance_is_valid_client_id, parse_binance_symbol},
    },
    core::{is_safe_identifier, ConnectorError, Product, Scope},
};

pub(crate) const SPOT_OPEN_ORDERS_PATH: &str = "/api/v3/openOrders";
pub(crate) const LINEAR_OPEN_ORDERS_PATH: &str = "/fapi/v1/openOrders";
pub(crate) const SPOT_ORDER_PATH: &str = "/api/v3/order";
pub(crate) const LINEAR_ORDER_PATH: &str = "/fapi/v1/order";
pub(crate) const SPOT_MY_TRADES_PATH: &str = "/api/v3/myTrades";
pub(crate) const LINEAR_USER_TRADES_PATH: &str = "/fapi/v1/userTrades";
pub(crate) const LINEAR_OPEN_ALGO_ORDERS_PATH: &str = "/fapi/v1/openAlgoOrders";

pub(crate) async fn fetch_binance_open_orders<C: Clock + ?Sized>(
    transport: &BinanceTransport,
    scope: &Scope,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Vec<BinanceOrderStatusSnapshot>>, ConnectorError> {
    validate_binance_read_scope(scope)?;
    let filter_native = match symbol {
        Some(sym) => Some(parse_binance_symbol(scope.product, sym)?.native),
        None => None,
    };
    let mut params = Vec::new();
    if let Some(native) = filter_native.as_deref() {
        params.push(("symbol", native));
    }
    let path = product_path(
        scope.product,
        SPOT_OPEN_ORDERS_PATH,
        LINEAR_OPEN_ORDERS_PATH,
    )?;
    let (payload, observed_at) = match transport
        .send_signed(scope.product, scope.mode, path, &params, clock, deadline)
        .await?
    {
        Ok(pair) => pair,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(parse_open_orders_array(
        &payload,
        scope.product,
        filter_native.as_deref(),
        observed_at,
    ))
}

pub(crate) async fn fetch_binance_order_status<C: Clock + ?Sized>(
    transport: &BinanceTransport,
    scope: &Scope,
    lookup: &BinanceOrderLookup,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BinanceOrderStatusSnapshot>, ConnectorError> {
    validate_binance_read_scope(scope)?;
    let parsed = parse_binance_symbol(scope.product, &lookup.symbol)?;
    let (id_param, id_val) = validate_order_lookup(lookup)?;
    let path = product_path(scope.product, SPOT_ORDER_PATH, LINEAR_ORDER_PATH)?;
    let params = [("symbol", parsed.native.as_str()), (id_param, id_val)];
    let (payload, observed_at) = match transport
        .send_signed(scope.product, scope.mode, path, &params, clock, deadline)
        .await?
    {
        Ok(pair) => pair,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(parse_order_status_row(
        scope.product,
        &payload,
        lookup,
        &parsed,
        observed_at,
    ))
}

pub(crate) async fn fetch_binance_my_trades<C: Clock + ?Sized>(
    transport: &BinanceTransport,
    scope: &Scope,
    query: &BinanceMyTradesQuery,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Vec<BinanceTradeFill>>, ConnectorError> {
    validate_binance_read_scope(scope)?;
    let parsed = parse_binance_symbol(scope.product, &query.symbol)?;
    let owned_params = validate_and_build_trade_params(&parsed.native, query)?;
    let params: Vec<(&str, &str)> = owned_params.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let path = product_path(scope.product, SPOT_MY_TRADES_PATH, LINEAR_USER_TRADES_PATH)?;
    let (payload, _observed_at) = match transport
        .send_signed(scope.product, scope.mode, path, &params, clock, deadline)
        .await?
    {
        Ok(pair) => pair,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(parse_my_trades_array(
        &payload,
        scope.product,
        &parsed,
        query.order_id.as_deref(),
    ))
}

pub(crate) async fn fetch_binance_open_algo_orders<C: Clock + ?Sized>(
    transport: &BinanceTransport,
    scope: &Scope,
    symbol: &str,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Vec<BinanceAlgoOrderSnapshot>>, ConnectorError> {
    validate_binance_read_scope(scope)?;
    if scope.product != Product::Linear {
        return Err(ConnectorError::unsupported(
            "binance_algo_orders_requires_linear",
        ));
    }
    let parsed = parse_binance_symbol(Product::Linear, symbol)?;
    let params = [
        ("symbol", parsed.native.as_str()),
        ("algoType", "CONDITIONAL"),
    ];
    let (payload, observed_at) = match transport
        .send_signed(
            scope.product,
            scope.mode,
            LINEAR_OPEN_ALGO_ORDERS_PATH,
            &params,
            clock,
            deadline,
        )
        .await?
    {
        Ok(pair) => pair,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(parse_open_algo_orders_array(&payload, &parsed, observed_at))
}

fn validate_order_lookup(
    lookup: &BinanceOrderLookup,
) -> Result<(&'static str, &str), ConnectorError> {
    match (&lookup.order_id, &lookup.orig_client_order_id) {
        (Some(order_id), None) => {
            if !is_safe_identifier(order_id) {
                return Err(ConnectorError::invalid_config("invalid_binance_order_id"));
            }
            Ok(("orderId", order_id.as_str()))
        }
        (None, Some(client_id)) => {
            if !binance_is_valid_client_id(client_id) {
                return Err(ConnectorError::invalid_config(
                    "invalid_binance_client_order_id",
                ));
            }
            Ok(("origClientOrderId", client_id.as_str()))
        }
        (Some(_), Some(_)) | (None, None) => Err(ConnectorError::invalid_config(
            "binance_order_lookup_requires_exactly_one_id",
        )),
    }
}

fn validate_and_build_trade_params(
    native: &str,
    query: &BinanceMyTradesQuery,
) -> Result<Vec<(&'static str, String)>, ConnectorError> {
    let mut out = vec![("symbol", native.to_owned())];
    if let Some(order_id) = &query.order_id {
        if !is_safe_identifier(order_id) {
            return Err(ConnectorError::invalid_config("invalid_binance_order_id"));
        }
        out.push(("orderId", order_id.clone()));
    }
    if let Some(from_id) = query.from_id {
        out.push(("fromId", from_id.to_string()));
    }
    if let Some(start_ms) = query.start_time_ms {
        if start_ms < 0 {
            return Err(ConnectorError::invalid_config("invalid_binance_start_time"));
        }
        out.push(("startTime", start_ms.to_string()));
    }
    if let Some(limit) = query.limit {
        if limit == 0 || limit > 1_000 {
            return Err(ConnectorError::invalid_config(
                "invalid_binance_trades_limit",
            ));
        }
        out.push(("limit", limit.to_string()));
    }
    Ok(out)
}
