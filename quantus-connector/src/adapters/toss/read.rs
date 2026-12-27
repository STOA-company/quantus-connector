//! Read-only Toss Securities API calls over `NoRetry` HTTP transport.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use rust_decimal::Decimal;

use crate::{
    adapters::toss::{
        env::{market_currency_str, validate_toss_symbol},
        http::{validate_toss_read_scope, TossTransport},
        read_orders_parse::{parse_toss_orders_page, verify_open_order_rows},
        read_parse::{parse_toss_balances, parse_toss_funding_snapshot, parse_toss_quote},
        read_positions::{allocate_toss_sellable, group_toss_holdings},
        types::{TossFundingSnapshot, TossOrderRecord, TossOrderSnapshot, TossPositionSnapshot},
    },
    core::{BalanceSnapshot, ConnectorError, Instrument, Market, Product, Quote, Scope},
};

pub(crate) const TOSS_PRICES_PATH: &str = "/api/v1/prices";
pub(crate) const TOSS_ORDERBOOK_PATH: &str = "/api/v1/orderbook";
pub(crate) const TOSS_BUYING_POWER_PATH: &str = "/api/v1/buying-power";
pub(crate) const TOSS_HOLDINGS_PATH: &str = "/api/v1/holdings";
pub(crate) const TOSS_EXCHANGE_RATE_PATH: &str = "/api/v1/exchange-rate";
pub(crate) const TOSS_SELLABLE_PATH: &str = "/api/v1/sellable-quantity";
pub(crate) const TOSS_ORDERS_PATH: &str = "/api/v1/orders";

pub(crate) async fn fetch_toss_quote<C: Clock + ?Sized>(
    transport: &TossTransport,
    scope: &Scope,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Quote>, ConnectorError> {
    validate_toss_read_scope(scope, transport.env, transport.allow_us_pilot)?;
    if instrument.market != scope.market {
        return Err(ConnectorError::unsupported("instrument_market_mismatch"));
    }
    if instrument.product != Product::Spot {
        return Err(ConnectorError::unsupported("unsupported_toss_product"));
    }
    let expected_ccy = market_currency_str(scope.market)?;
    if instrument.currency.as_str() != expected_ccy {
        return Err(ConnectorError::unsupported("instrument_currency_mismatch"));
    }
    let symbol = validate_toss_symbol(scope.market, &instrument.symbol)?;

    let (prices_val, _) = match transport
        .get_json(
            scope.mode,
            TOSS_PRICES_PATH,
            &[("symbols", symbol.as_str())],
            clock,
            deadline,
        )
        .await?
    {
        Ok(ok) => ok,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let (book_val, observed_at) = match transport
        .get_json(
            scope.mode,
            TOSS_ORDERBOOK_PATH,
            &[("symbol", symbol.as_str())],
            clock,
            deadline,
        )
        .await?
    {
        Ok(ok) => ok,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    Ok(parse_toss_quote(
        &prices_val,
        &book_val,
        scope.market,
        &symbol,
        observed_at,
    ))
}

pub(crate) async fn fetch_toss_balances<C: Clock + ?Sized>(
    transport: &TossTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    validate_toss_read_scope(scope, transport.env, transport.allow_us_pilot)?;
    let expected_ccy = market_currency_str(scope.market)?;
    let (holdings_val, _) = match transport
        .get_json(scope.mode, TOSS_HOLDINGS_PATH, &[], clock, deadline)
        .await?
    {
        Ok(ok) => ok,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let (cash_val, observed_at) = match transport
        .get_json(
            scope.mode,
            TOSS_BUYING_POWER_PATH,
            &[("currency", expected_ccy)],
            clock,
            deadline,
        )
        .await?
    {
        Ok(ok) => ok,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    Ok(parse_toss_balances(
        &holdings_val,
        &cash_val,
        scope.market,
        observed_at,
    ))
}

pub(crate) async fn fetch_toss_funding_snapshot<C: Clock + ?Sized>(
    transport: &TossTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<TossFundingSnapshot>, ConnectorError> {
    validate_toss_read_scope(scope, transport.env, transport.allow_us_pilot)?;
    if scope.market != Market::Us || !transport.allow_us_pilot {
        return Err(ConnectorError::unsupported(
            "toss_us_funding_requires_pilot",
        ));
    }
    let (usd_val, _) = match transport
        .get_json(
            scope.mode,
            TOSS_BUYING_POWER_PATH,
            &[("currency", "USD")],
            clock,
            deadline,
        )
        .await?
    {
        Ok(ok) => ok,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let (krw_val, _) = match transport
        .get_json(
            scope.mode,
            TOSS_BUYING_POWER_PATH,
            &[("currency", "KRW")],
            clock,
            deadline,
        )
        .await?
    {
        Ok(ok) => ok,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let (rate_val, observed_at) = match transport
        .get_json(
            scope.mode,
            TOSS_EXCHANGE_RATE_PATH,
            &[("baseCurrency", "USD"), ("quoteCurrency", "KRW")],
            clock,
            deadline,
        )
        .await?
    {
        Ok(ok) => ok,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    Ok(parse_toss_funding_snapshot(
        &usd_val,
        &krw_val,
        &rate_val,
        observed_at,
    ))
}

pub(crate) async fn fetch_toss_positions<C: Clock + ?Sized>(
    transport: &TossTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Vec<TossPositionSnapshot>>, ConnectorError> {
    validate_toss_read_scope(scope, transport.env, transport.allow_us_pilot)?;
    let (holdings_val, _) = match transport
        .get_json(scope.mode, TOSS_HOLDINGS_PATH, &[], clock, deadline)
        .await?
    {
        Ok(ok) => ok,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let groups = match group_toss_holdings(&holdings_val, scope.market) {
        Ok(groups) => groups,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let mut all_positions = Vec::new();
    for (symbol, rows) in groups {
        let (sellable_val, observed_at) = match transport
            .get_json(
                scope.mode,
                TOSS_SELLABLE_PATH,
                &[("symbol", symbol.as_str())],
                clock,
                deadline,
            )
            .await?
        {
            Ok(ok) => ok,
            Err(reason) => return Ok(Observed::Unknown { reason }),
        };
        match allocate_toss_sellable(scope.market, &rows, &sellable_val, observed_at) {
            Ok((_, mut chunk)) => all_positions.append(&mut chunk),
            Err(reason) => return Ok(Observed::Unknown { reason }),
        }
    }
    Ok(Observed::Known(all_positions))
}

pub(crate) async fn fetch_toss_sellable_quantity<C: Clock + ?Sized>(
    transport: &TossTransport,
    scope: &Scope,
    symbol: &str,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Decimal>, ConnectorError> {
    validate_toss_read_scope(scope, transport.env, transport.allow_us_pilot)?;
    let valid_symbol = validate_toss_symbol(scope.market, symbol)?;
    let (holdings_val, _) = match transport
        .get_json(scope.mode, TOSS_HOLDINGS_PATH, &[], clock, deadline)
        .await?
    {
        Ok(ok) => ok,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let groups = match group_toss_holdings(&holdings_val, scope.market) {
        Ok(groups) => groups,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let Some((_, rows)) = groups.into_iter().find(|(sym, _)| sym == &valid_symbol) else {
        return Ok(Observed::Known(Decimal::ZERO));
    };
    let (sellable_val, observed_at) = match transport
        .get_json(
            scope.mode,
            TOSS_SELLABLE_PATH,
            &[("symbol", valid_symbol.as_str())],
            clock,
            deadline,
        )
        .await?
    {
        Ok(ok) => ok,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    match allocate_toss_sellable(scope.market, &rows, &sellable_val, observed_at) {
        Ok((total_sellable, _)) => Ok(Observed::Known(total_sellable)),
        Err(reason) => Ok(Observed::Unknown { reason }),
    }
}

pub(crate) async fn fetch_toss_open_orders<C: Clock + ?Sized>(
    transport: &TossTransport,
    scope: &Scope,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Vec<TossOrderSnapshot>>, ConnectorError> {
    validate_toss_read_scope(scope, transport.env, transport.allow_us_pilot)?;
    let valid_symbol = match symbol {
        Some(raw) => Some(validate_toss_symbol(scope.market, raw)?),
        None => None,
    };
    let mut params = vec![("status", "OPEN")];
    if let Some(sym) = valid_symbol.as_deref() {
        params.push(("symbol", sym));
    }
    let (val, observed_at) = match transport
        .get_json(scope.mode, TOSS_ORDERS_PATH, &params, clock, deadline)
        .await?
    {
        Ok(ok) => ok,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    Ok(
        match parse_toss_orders_page(&val, scope.market, valid_symbol.as_deref(), observed_at) {
            Observed::Known(records) => {
                let rows: Vec<TossOrderSnapshot> =
                    records.into_iter().map(|record| record.snapshot).collect();
                match verify_open_order_rows(&rows) {
                    Ok(()) => Observed::Known(rows),
                    Err(reason) => Observed::Unknown { reason },
                }
            }
            Observed::Unknown { reason } => Observed::Unknown { reason },
        },
    )
}

pub(crate) async fn fetch_toss_orders_for_reconcile<C: Clock + ?Sized>(
    transport: &TossTransport,
    scope: &Scope,
    symbol: &str,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Vec<TossOrderRecord>>, ConnectorError> {
    validate_toss_read_scope(scope, transport.env, transport.allow_us_pilot)?;
    let valid_symbol = validate_toss_symbol(scope.market, symbol)?;
    let (val, observed_at) = match transport
        .get_json(
            scope.mode,
            TOSS_ORDERS_PATH,
            &[("symbol", valid_symbol.as_str())],
            clock,
            deadline,
        )
        .await?
    {
        Ok(ok) => ok,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    Ok(parse_toss_orders_page(
        &val,
        scope.market,
        Some(valid_symbol.as_str()),
        observed_at,
    ))
}
