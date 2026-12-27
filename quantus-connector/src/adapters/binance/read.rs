//! Read-only Binance market data and account queries (balances, quote, depth, rules, positions, funding).
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::binance::{
        env::validate_binance_read_scope,
        http::BinanceTransport,
        read_parse::{parse_balances_payload, parse_order_book, parse_ticker_quote},
        read_position_parse::{parse_funding_rate, parse_positions},
        read_rules_parse::parse_exchange_rules,
        types::{
            parse_binance_symbol, BinanceExchangeRule, BinanceFundingRate,
            BinanceOrderBookSnapshot, BinancePositionSnapshot,
        },
    },
    core::{
        AssetClass, BalanceSnapshot, ConnectorError, Instrument, Market, Product, Quote, Scope,
    },
};

pub(crate) const SPOT_BALANCE_PATH: &str = "/api/v3/account";
pub(crate) const LINEAR_BALANCE_PATH: &str = "/fapi/v2/balance";
pub(crate) const SPOT_TICKER_PATH: &str = "/api/v3/ticker/24hr";
pub(crate) const LINEAR_TICKER_PATH: &str = "/fapi/v1/ticker/24hr";
pub(crate) const SPOT_DEPTH_PATH: &str = "/api/v3/depth";
pub(crate) const LINEAR_DEPTH_PATH: &str = "/fapi/v1/depth";
pub(crate) const SPOT_EXCHANGE_INFO_PATH: &str = "/api/v3/exchangeInfo";
pub(crate) const LINEAR_EXCHANGE_INFO_PATH: &str = "/fapi/v1/exchangeInfo";
pub(crate) const LINEAR_POSITION_RISK_PATH: &str = "/fapi/v2/positionRisk";
pub(crate) const LINEAR_PREMIUM_INDEX_PATH: &str = "/fapi/v1/premiumIndex";

pub(crate) async fn fetch_binance_balances<C: Clock + ?Sized>(
    transport: &BinanceTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    validate_binance_read_scope(scope)?;
    let path = product_path(scope.product, SPOT_BALANCE_PATH, LINEAR_BALANCE_PATH)?;
    let (payload, observed_at) = match transport
        .send_signed(scope.product, scope.mode, path, &[], clock, deadline)
        .await?
    {
        Ok(pair) => pair,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(parse_balances_payload(scope.product, &payload, observed_at))
}

pub(crate) async fn fetch_binance_quote<C: Clock + ?Sized>(
    transport: &BinanceTransport,
    scope: &Scope,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Quote>, ConnectorError> {
    validate_binance_read_scope(scope)?;
    if instrument.market != Market::Crypto || instrument.asset_class != AssetClass::Crypto {
        return Err(ConnectorError::unsupported("unsupported_instrument"));
    }
    if instrument.product != scope.product {
        return Err(ConnectorError::unsupported(
            "binance_scope_product_mismatch",
        ));
    }
    let parsed = parse_binance_symbol(scope.product, &instrument.symbol)?;
    if instrument.currency.as_str() != parsed.quote {
        return Err(ConnectorError::unsupported(
            "binance_quote_currency_mismatch",
        ));
    }
    let path = product_path(scope.product, SPOT_TICKER_PATH, LINEAR_TICKER_PATH)?;
    let params = [("symbol", parsed.native.as_str())];
    let (payload, ref_now) = match transport
        .send_public(scope.product, scope.mode, path, &params, clock, deadline)
        .await?
    {
        Ok(pair) => pair,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(parse_ticker_quote(
        &payload,
        scope.product,
        &parsed,
        ref_now,
    ))
}

pub(crate) async fn fetch_binance_order_book<C: Clock + ?Sized>(
    transport: &BinanceTransport,
    scope: &Scope,
    symbol: &str,
    limit: Option<u16>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BinanceOrderBookSnapshot>, ConnectorError> {
    validate_binance_read_scope(scope)?;
    let parsed = parse_binance_symbol(scope.product, symbol)?;
    let depth_limit = limit.unwrap_or(20);
    if depth_limit == 0 || depth_limit > 1_000 {
        return Err(ConnectorError::invalid_config(
            "invalid_binance_depth_limit",
        ));
    }
    let limit_str = depth_limit.to_string();
    let path = product_path(scope.product, SPOT_DEPTH_PATH, LINEAR_DEPTH_PATH)?;
    let params = [
        ("symbol", parsed.native.as_str()),
        ("limit", limit_str.as_str()),
    ];
    let (payload, observed_at) = match transport
        .send_public(scope.product, scope.mode, path, &params, clock, deadline)
        .await?
    {
        Ok(pair) => pair,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(parse_order_book(
        &payload,
        scope.product,
        &parsed,
        observed_at,
    ))
}

pub(crate) async fn fetch_binance_exchange_rules<C: Clock + ?Sized>(
    transport: &BinanceTransport,
    scope: &Scope,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Vec<BinanceExchangeRule>>, ConnectorError> {
    validate_binance_read_scope(scope)?;
    let filter_native = match symbol {
        Some(sym) => Some(parse_binance_symbol(scope.product, sym)?.native),
        None => None,
    };
    let path = product_path(
        scope.product,
        SPOT_EXCHANGE_INFO_PATH,
        LINEAR_EXCHANGE_INFO_PATH,
    )?;
    let (payload, observed_at) = match transport
        .send_public(scope.product, scope.mode, path, &[], clock, deadline)
        .await?
    {
        Ok(pair) => pair,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(parse_exchange_rules(
        &payload,
        scope.product,
        filter_native.as_deref(),
        observed_at,
    ))
}

pub(crate) async fn fetch_binance_positions<C: Clock + ?Sized>(
    transport: &BinanceTransport,
    scope: &Scope,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Vec<BinancePositionSnapshot>>, ConnectorError> {
    validate_binance_read_scope(scope)?;
    if scope.product != Product::Linear {
        return Err(ConnectorError::unsupported(
            "binance_positions_requires_linear",
        ));
    }
    let filter_native = match symbol {
        Some(sym) => Some(parse_binance_symbol(Product::Linear, sym)?.native),
        None => None,
    };
    let mut params = Vec::new();
    if let Some(native) = filter_native.as_deref() {
        params.push(("symbol", native));
    }
    let (payload, observed_at) = match transport
        .send_signed(
            scope.product,
            scope.mode,
            LINEAR_POSITION_RISK_PATH,
            &params,
            clock,
            deadline,
        )
        .await?
    {
        Ok(pair) => pair,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(parse_positions(
        &payload,
        filter_native.as_deref(),
        observed_at,
    ))
}

pub(crate) async fn fetch_binance_funding_rate<C: Clock + ?Sized>(
    transport: &BinanceTransport,
    scope: &Scope,
    symbol: &str,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BinanceFundingRate>, ConnectorError> {
    validate_binance_read_scope(scope)?;
    if scope.product != Product::Linear {
        return Err(ConnectorError::unsupported(
            "binance_funding_rate_requires_linear",
        ));
    }
    let parsed = parse_binance_symbol(Product::Linear, symbol)?;
    let params = [("symbol", parsed.native.as_str())];
    let (payload, ref_now) = match transport
        .send_public(
            scope.product,
            scope.mode,
            LINEAR_PREMIUM_INDEX_PATH,
            &params,
            clock,
            deadline,
        )
        .await?
    {
        Ok(pair) => pair,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(parse_funding_rate(&payload, &parsed, ref_now))
}

pub(crate) fn product_path(
    product: Product,
    spot: &'static str,
    linear: &'static str,
) -> Result<&'static str, ConnectorError> {
    match product {
        Product::Spot => Ok(spot),
        Product::Linear => Ok(linear),
        Product::Future | Product::Option => {
            Err(ConnectorError::unsupported("unsupported_binance_product"))
        }
    }
}
