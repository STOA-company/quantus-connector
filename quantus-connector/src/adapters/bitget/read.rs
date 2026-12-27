//! Read-only Bitget V2/V3 queries: quote, market rules, funding rate, balances, positions, leverage.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::bitget::{
        http::{validate_bitget_read_scope, BitgetApiVersion, BitgetTransport, UtaGetRoute},
        read_parse::{
            parse_balances_linear_v2, parse_balances_spot_v2, parse_balances_uta_v3,
            parse_funding_rate, parse_leverage_snapshot, parse_market_rules, parse_positions_v2,
            parse_positions_v3, parse_ticker_quote,
        },
        types::{
            parse_bitget_symbol, BitgetFundingRate, BitgetLeverageSnapshot, BitgetMarginMode,
            BitgetMarketRule, BitgetPositionSnapshot,
        },
    },
    core::{
        AssetClass, BalanceSnapshot, ConnectorError, Instrument, Market, Product, Quote, Scope,
    },
};

pub(crate) const BITGET_SPOT_TICKER_PATH: &str = "/api/v2/spot/market/tickers";
pub(crate) const BITGET_MIX_TICKER_PATH: &str = "/api/v2/mix/market/ticker";
pub(crate) const BITGET_SPOT_MARKETS_PATH: &str = "/api/v2/spot/public/symbols";
pub(crate) const BITGET_MIX_MARKETS_PATH: &str = "/api/v2/mix/market/contracts";
pub(crate) const BITGET_MIX_FUNDING_PATH: &str = "/api/v2/mix/market/current-fund-rate";
pub(crate) const BITGET_SPOT_BALANCE_PATH: &str = "/api/v2/spot/account/assets";
pub(crate) const BITGET_MIX_BALANCE_PATH: &str = "/api/v2/mix/account/accounts";
pub(crate) const BITGET_MIX_ACCOUNT_PATH: &str = "/api/v2/mix/account/account";
pub(crate) const BITGET_MIX_POSITIONS_PATH: &str = "/api/v2/mix/position/all-position";
pub(crate) const BITGET_UTA_BALANCE_PATH: &str = "/api/v3/account/assets";
pub(crate) const BITGET_UTA_POSITIONS_PATH: &str = "/api/v3/position/current-position";

pub(crate) async fn fetch_bitget_quote<C: Clock + ?Sized>(
    transport: &BitgetTransport,
    scope: &Scope,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Quote>, ConnectorError> {
    validate_bitget_read_scope(scope)?;
    if instrument.market != Market::Crypto || instrument.asset_class != AssetClass::Crypto {
        return Err(ConnectorError::unsupported("unsupported_instrument"));
    }
    if instrument.product != scope.product {
        return Err(ConnectorError::unsupported("bitget_scope_product_mismatch"));
    }
    let parsed = parse_bitget_symbol(scope.product, transport.demo, &instrument.symbol)?;
    if instrument.currency.as_str() != parsed.quote {
        return Err(ConnectorError::unsupported(
            "bitget_quote_currency_mismatch",
        ));
    }
    let (path, params): (&str, Vec<(&str, &str)>) = match scope.product {
        Product::Spot => (BITGET_SPOT_TICKER_PATH, vec![("symbol", &parsed.native)]),
        Product::Linear => (
            BITGET_MIX_TICKER_PATH,
            vec![
                ("productType", transport.product_type()),
                ("symbol", &parsed.native),
            ],
        ),
        Product::Future | Product::Option => {
            return Err(ConnectorError::unsupported("unsupported_bitget_product"));
        }
    };
    let (env, ref_now) = match transport
        .public_get(scope.mode, path, &params, clock, deadline)
        .await?
    {
        Ok(pair) => pair,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(parse_ticker_quote(&env, scope.product, &parsed, ref_now))
}

pub(crate) async fn fetch_bitget_exchange_rules<C: Clock + ?Sized>(
    transport: &BitgetTransport,
    scope: &Scope,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Vec<BitgetMarketRule>>, ConnectorError> {
    validate_bitget_read_scope(scope)?;
    let filter_native = match symbol {
        Some(sym) => Some(parse_bitget_symbol(scope.product, transport.demo, sym)?.native),
        None => None,
    };
    let (path, params): (&str, Vec<(&str, &str)>) = match scope.product {
        Product::Spot => (BITGET_SPOT_MARKETS_PATH, Vec::new()),
        Product::Linear => (
            BITGET_MIX_MARKETS_PATH,
            vec![("productType", transport.product_type())],
        ),
        Product::Future | Product::Option => {
            return Err(ConnectorError::unsupported("unsupported_bitget_product"));
        }
    };
    let (env, observed_at) = match transport
        .public_get(scope.mode, path, &params, clock, deadline)
        .await?
    {
        Ok(pair) => pair,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(parse_market_rules(
        &env,
        scope.product,
        filter_native.as_deref(),
        observed_at,
    ))
}

pub(crate) async fn fetch_bitget_funding_rate<C: Clock + ?Sized>(
    transport: &BitgetTransport,
    scope: &Scope,
    symbol: &str,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BitgetFundingRate>, ConnectorError> {
    validate_bitget_read_scope(scope)?;
    if scope.product != Product::Linear {
        return Err(ConnectorError::unsupported(
            "bitget_funding_rate_requires_linear",
        ));
    }
    let parsed = parse_bitget_symbol(Product::Linear, transport.demo, symbol)?;
    let params = [
        ("productType", transport.product_type()),
        ("symbol", parsed.native.as_str()),
    ];
    let (env, observed_at) = match transport
        .public_get(
            scope.mode,
            BITGET_MIX_FUNDING_PATH,
            &params,
            clock,
            deadline,
        )
        .await?
    {
        Ok(pair) => pair,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(parse_funding_rate(&env, &parsed.canonical, observed_at))
}

pub(crate) async fn fetch_bitget_balances<C: Clock + ?Sized>(
    transport: &BitgetTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    validate_bitget_read_scope(scope)?;
    let (v2_path, v2_params): (&str, Vec<(&str, &str)>) = match scope.product {
        Product::Spot => (BITGET_SPOT_BALANCE_PATH, Vec::new()),
        Product::Linear => (
            BITGET_MIX_BALANCE_PATH,
            vec![("productType", transport.product_type())],
        ),
        Product::Future | Product::Option => {
            return Err(ConnectorError::unsupported("unsupported_bitget_product"));
        }
    };
    let (version, env, observed_at) = match transport
        .signed_get_with_uta(
            scope.mode,
            &UtaGetRoute {
                v2_path,
                v2_params: &v2_params,
                v3_path: BITGET_UTA_BALANCE_PATH,
                v3_params: &[],
            },
            clock,
            deadline,
        )
        .await?
    {
        Ok(triple) => triple,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(match (version, scope.product) {
        (BitgetApiVersion::UnifiedV3, _) => parse_balances_uta_v3(&env, scope.product, observed_at),
        (BitgetApiVersion::ClassicV2, Product::Spot) => parse_balances_spot_v2(&env, observed_at),
        (BitgetApiVersion::ClassicV2, Product::Linear) => {
            parse_balances_linear_v2(&env, observed_at)
        }
        (BitgetApiVersion::ClassicV2, Product::Future | Product::Option) => Observed::Unknown {
            reason: "unsupported_bitget_product".to_owned(),
        },
    })
}

pub(crate) async fn fetch_bitget_positions<C: Clock + ?Sized>(
    transport: &BitgetTransport,
    scope: &Scope,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Vec<BitgetPositionSnapshot>>, ConnectorError> {
    validate_bitget_read_scope(scope)?;
    if scope.product != Product::Linear {
        return Err(ConnectorError::unsupported(
            "bitget_positions_requires_linear",
        ));
    }
    let filter_canonical = match symbol {
        Some(sym) => Some(parse_bitget_symbol(Product::Linear, transport.demo, sym)?.canonical),
        None => None,
    };
    let v2_params = [
        ("productType", transport.product_type()),
        ("marginCoin", "USDT"),
    ];
    let v3_params = [("category", "USDT-FUTURES")];
    let (version, env, observed_at) = match transport
        .signed_get_with_uta(
            scope.mode,
            &UtaGetRoute {
                v2_path: BITGET_MIX_POSITIONS_PATH,
                v2_params: &v2_params,
                v3_path: BITGET_UTA_POSITIONS_PATH,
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
        BitgetApiVersion::ClassicV2 => parse_positions_v2(
            &env,
            transport.demo,
            filter_canonical.as_deref(),
            observed_at,
        ),
        BitgetApiVersion::UnifiedV3 => {
            parse_positions_v3(&env, filter_canonical.as_deref(), observed_at)
        }
    })
}

pub(crate) async fn fetch_bitget_leverage<C: Clock + ?Sized>(
    transport: &BitgetTransport,
    scope: &Scope,
    symbol: &str,
    requested_mode: BitgetMarginMode,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BitgetLeverageSnapshot>, ConnectorError> {
    validate_bitget_read_scope(scope)?;
    if scope.product != Product::Linear {
        return Err(ConnectorError::unsupported(
            "bitget_leverage_requires_linear",
        ));
    }
    if transport.is_uta() {
        return Err(ConnectorError::unsupported(
            "bitget_uta_leverage_unsupported",
        ));
    }
    let parsed = parse_bitget_symbol(Product::Linear, transport.demo, symbol)?;
    let params = [
        ("productType", transport.product_type()),
        ("symbol", parsed.native.as_str()),
        ("marginCoin", "USDT"),
    ];
    let (env, observed_at) = match transport
        .signed_get(
            scope.mode,
            BITGET_MIX_ACCOUNT_PATH,
            &params,
            clock,
            deadline,
        )
        .await?
    {
        Ok(pair) => pair,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(parse_leverage_snapshot(
        &env,
        &parsed,
        requested_mode,
        observed_at,
    ))
}
