//! Read-only Bybit V5 queries: quote, UTA balances, account config, positions, exposure, and funding rate.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::bybit::{
        http::{validate_bybit_read_scope, BybitTransport},
        read_orders::BYBIT_ORDER_REALTIME_PATH,
        read_parse::{parse_account_config, parse_ticker_quote, parse_uta_balances},
        read_position_parse::{
            has_duplicate_position, parse_exposure_orders_page, parse_exposure_positions_page,
            parse_positions_page,
        },
        types::{
            parse_bybit_symbol, product_category, BybitAccountConfig, BybitExposureOrder,
            BybitExposurePosition, BybitFundingRate, BybitMarginMode, BybitOtherAccountExposure,
            BybitPositionSnapshot,
        },
    },
    core::{
        AssetClass, BalanceSnapshot, ConnectorError, Instrument, Market, Product, Quote, Scope,
    },
    page::{collect_pages, Page},
};

pub(crate) const BYBIT_TICKERS_PATH: &str = "/v5/market/tickers";
pub(crate) const BYBIT_WALLET_BALANCE_PATH: &str = "/v5/account/wallet-balance";
pub(crate) const BYBIT_ACCOUNT_INFO_PATH: &str = "/v5/account/info";
pub(crate) const BYBIT_POSITION_LIST_PATH: &str = "/v5/position/list";

pub(crate) async fn fetch_bybit_quote<C: Clock + ?Sized>(
    transport: &BybitTransport,
    scope: &Scope,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Quote>, ConnectorError> {
    validate_bybit_read_scope(scope)?;
    if instrument.market != Market::Crypto || instrument.asset_class != AssetClass::Crypto {
        return Err(ConnectorError::unsupported("unsupported_instrument"));
    }
    if instrument.product != scope.product {
        return Err(ConnectorError::unsupported("bybit_scope_product_mismatch"));
    }
    let parsed = parse_bybit_symbol(scope.product, &instrument.symbol)?;
    if instrument.currency.as_str() != parsed.quote {
        return Err(ConnectorError::unsupported("bybit_quote_currency_mismatch"));
    }
    let category = product_category(scope.product)?;
    let params = [("category", category), ("symbol", parsed.native.as_str())];
    let (env, ref_now) = match transport
        .public_get(scope.mode, BYBIT_TICKERS_PATH, &params, clock, deadline)
        .await?
    {
        Ok(pair) => pair,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(parse_ticker_quote(&env, scope.product, &parsed, ref_now))
}

pub(crate) async fn fetch_bybit_balances<C: Clock + ?Sized>(
    transport: &BybitTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    validate_bybit_read_scope(scope)?;
    let params = [("accountType", "UNIFIED")];
    let (env, observed_at) = match transport
        .signed_get(
            scope.mode,
            BYBIT_WALLET_BALANCE_PATH,
            &params,
            clock,
            deadline,
        )
        .await?
    {
        Ok(pair) => pair,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    Ok(parse_uta_balances(&env, scope.product, observed_at))
}

pub(crate) async fn fetch_bybit_account_config<C: Clock + ?Sized>(
    transport: &BybitTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BybitAccountConfig>, ConnectorError> {
    validate_bybit_read_scope(scope)?;
    let (env, observed_at) = match transport
        .signed_get(scope.mode, BYBIT_ACCOUNT_INFO_PATH, &[], clock, deadline)
        .await?
    {
        Ok(pair) => pair,
        Err(err) => return Ok(Observed::Unknown { reason: err.reason }),
    };
    parse_account_config(&env, observed_at)
}

pub(crate) async fn fetch_bybit_positions<C: Clock + ?Sized>(
    transport: &BybitTransport,
    scope: &Scope,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Vec<BybitPositionSnapshot>>, ConnectorError> {
    validate_bybit_read_scope(scope)?;
    if scope.product != Product::Linear {
        return Err(ConnectorError::unsupported(
            "bybit_positions_requires_linear",
        ));
    }
    let filter_canonical = match symbol {
        Some(sym) => Some(parse_bybit_symbol(Product::Linear, sym)?.canonical),
        None => None,
    };
    let account_cfg = match fetch_bybit_account_config(transport, scope, clock, deadline).await? {
        Observed::Known(cfg) => cfg,
        Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
    };
    let collected = collect_pages(transport.max_pages, |cursor| {
        fetch_positions_page(
            transport,
            scope,
            account_cfg.margin_mode,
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
    let mut positions = pages.items;
    if has_duplicate_position(&positions) {
        return Ok(Observed::Unknown {
            reason: "bybit_positions_duplicate_row".to_owned(),
        });
    }
    if let Some(wanted) = filter_canonical {
        positions.retain(|pos| pos.symbol == wanted);
    }
    Ok(Observed::Known(positions))
}

pub(crate) async fn fetch_bybit_other_account_exposure<C: Clock + ?Sized>(
    transport: &BybitTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BybitOtherAccountExposure>, ConnectorError> {
    validate_bybit_read_scope(scope)?;
    if scope.product != Product::Linear {
        return Err(ConnectorError::unsupported(
            "bybit_other_exposure_requires_linear",
        ));
    }
    let scopes: [(&str, Option<&str>); 2] = [("linear", Some("USDC")), ("inverse", None)];
    let mut positions = Vec::new();
    let mut orders = Vec::new();
    let mut last_observed = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    for (category, settle_coin) in scopes {
        let pos_pages = collect_pages(transport.max_pages, |cursor| {
            fetch_exposure_positions_page(
                transport,
                scope,
                category,
                settle_coin,
                cursor,
                clock,
                deadline,
            )
        })
        .await;
        match pos_pages {
            Observed::Known(collected) => positions.extend(collected.items),
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        }
        let ord_pages = collect_pages(transport.max_pages, |cursor| {
            fetch_exposure_orders_page(
                transport,
                scope,
                category,
                settle_coin,
                cursor,
                clock,
                deadline,
            )
        })
        .await;
        match ord_pages {
            Observed::Known(collected) => {
                last_observed = collected.last_observed_at;
                orders.extend(collected.items);
            }
            Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
        }
    }
    Ok(Observed::Known(BybitOtherAccountExposure {
        positions,
        orders,
        observed_at: last_observed,
    }))
}

pub(crate) fn fetch_bybit_funding_rate_unsupported(
    scope: &Scope,
    _symbol: &str,
) -> Result<Observed<BybitFundingRate>, ConnectorError> {
    validate_bybit_read_scope(scope)?;
    Err(ConnectorError::unsupported(
        "bybit_funding_rate_unsupported",
    ))
}

async fn fetch_positions_page<C: Clock + ?Sized>(
    transport: &BybitTransport,
    scope: &Scope,
    account_margin_mode: Option<BybitMarginMode>,
    cursor: Option<String>,
    clock: &C,
    deadline: Deadline,
) -> Observed<Page<BybitPositionSnapshot>> {
    let mut params = vec![
        ("category", "linear"),
        ("settleCoin", "USDT"),
        ("limit", "200"),
    ];
    if let Some(cur) = cursor.as_deref() {
        params.push(("cursor", cur));
    }
    match transport
        .signed_get(
            scope.mode,
            BYBIT_POSITION_LIST_PATH,
            &params,
            clock,
            deadline,
        )
        .await
    {
        Ok(Ok((env, observed_at))) => parse_positions_page(&env, account_margin_mode, observed_at),
        Ok(Err(err)) => Observed::Unknown { reason: err.reason },
        Err(err) => Observed::Unknown {
            reason: err.to_string(),
        },
    }
}

async fn fetch_exposure_positions_page<C: Clock + ?Sized>(
    transport: &BybitTransport,
    scope: &Scope,
    category: &str,
    settle_coin: Option<&str>,
    cursor: Option<String>,
    clock: &C,
    deadline: Deadline,
) -> Observed<Page<BybitExposurePosition>> {
    let mut params = vec![("category", category)];
    if let Some(settle) = settle_coin {
        params.push(("settleCoin", settle));
    }
    params.push(("limit", "200"));
    if let Some(cur) = cursor.as_deref() {
        params.push(("cursor", cur));
    }
    match transport
        .signed_get(
            scope.mode,
            BYBIT_POSITION_LIST_PATH,
            &params,
            clock,
            deadline,
        )
        .await
    {
        Ok(Ok((env, observed_at))) => {
            parse_exposure_positions_page(&env, category, settle_coin, observed_at)
        }
        Ok(Err(err)) => Observed::Unknown { reason: err.reason },
        Err(err) => Observed::Unknown {
            reason: err.to_string(),
        },
    }
}

async fn fetch_exposure_orders_page<C: Clock + ?Sized>(
    transport: &BybitTransport,
    scope: &Scope,
    category: &str,
    settle_coin: Option<&str>,
    cursor: Option<String>,
    clock: &C,
    deadline: Deadline,
) -> Observed<Page<BybitExposureOrder>> {
    let mut params = vec![("category", category)];
    if let Some(settle) = settle_coin {
        params.push(("settleCoin", settle));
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
            parse_exposure_orders_page(&env, category, settle_coin, observed_at)
        }
        Ok(Err(err)) => Observed::Unknown { reason: err.reason },
        Err(err) => Observed::Unknown {
            reason: err.to_string(),
        },
    }
}
