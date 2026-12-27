//! DBFI read-only KR & US quote, order book, balances, and orderable quantity queries.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use rust_decimal::Decimal;
use serde_json::{json, Value};

use crate::{
    adapters::dbfi::{
        env::{resolve_us_venue, validate_dbfi_read_scope, DbfiUsVenue},
        http::DbfiTransport,
        read_parse::{currency_for_market, is_valid_us_symbol, normalize_input_symbol},
        read_parse_account::{
            parse_kr_balance_pair, parse_orderable_response, parse_us_balance_pages,
        },
        read_parse_quote::{parse_order_book_object, parse_quote_object},
        types::{DbfiOrderBookSnapshot, DbfiOrderableQuery, DbfiOrderableSnapshot},
    },
    core::{
        parse_strict_decimal, AssetClass, BalanceSnapshot, ConnectorError, Instrument, Market,
        Product, Quote, Scope,
    },
    order::OrderSide,
};

pub(crate) const KR_QUOTE_PATH: &str = "/api/v1/quote/kr-stock/inquiry/price";
pub(crate) const US_QUOTE_PATH: &str = "/api/v1/quote/overseas-stock/inquiry/price";
pub(crate) const KR_ORDERBOOK_PATH: &str = "/api/v1/quote/kr-stock/inquiry/orderbook";
pub(crate) const US_ORDERBOOK_PATH: &str = "/api/v1/quote/overseas-stock/inquiry/orderbook";
pub(crate) const KR_BALANCE_PATH: &str = "/api/v1/trading/kr-stock/inquiry/balance";
pub(crate) const KR_DEPOSIT_PATH: &str = "/api/v1/trading/kr-stock/inquiry/acnt-deposit";
pub(crate) const US_BALANCE_PATH: &str = "/api/v1/trading/overseas-stock/inquiry/balance-margin";
pub(crate) const KR_ABLE_QTY_PATH: &str = "/api/v1/trading/kr-stock/inquiry/able-orderqty";
pub(crate) const US_ABLE_QTY_PATH: &str = "/api/v1/trading/overseas-stock/inquiry/able-orderqty";

pub(crate) async fn fetch_quote<C: Clock + ?Sized>(
    transport: &DbfiTransport,
    scope: &Scope,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Quote>, ConnectorError> {
    let (path, market_code) = validate_quote_instrument(transport, scope, instrument)?;
    let body = json!({
        "In": { "InputCondMrktDivCode": market_code, "InputIscd1": instrument.symbol }
    });
    let obj = match transport.post_single_page_read(path, &body, deadline).await {
        Ok(map) => map,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    Ok(parse_quote_object(
        &obj,
        scope.market,
        &instrument.symbol,
        observed_at,
    ))
}

pub(crate) async fn fetch_order_book<C: Clock + ?Sized>(
    transport: &DbfiTransport,
    scope: &Scope,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<DbfiOrderBookSnapshot>, ConnectorError> {
    let (_, market_code) = validate_quote_instrument(transport, scope, instrument)?;
    let path = match scope.market {
        Market::Kr => KR_ORDERBOOK_PATH,
        Market::Us => US_ORDERBOOK_PATH,
        Market::Crypto => return Err(ConnectorError::unsupported("unsupported_market")),
    };
    let body = json!({
        "In": { "InputCondMrktDivCode": market_code, "InputIscd1": instrument.symbol }
    });
    let obj = match transport.post_single_page_read(path, &body, deadline).await {
        Ok(map) => map,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    Ok(parse_order_book_object(
        &obj,
        scope.market,
        &instrument.symbol,
        observed_at,
    ))
}

pub(crate) async fn fetch_balances<C: Clock + ?Sized>(
    transport: &DbfiTransport,
    scope: &Scope,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
    validate_dbfi_read_scope(scope, transport.allow_overseas)?;
    match scope.market {
        Market::Kr => {
            let bal_body = json!({ "In": { "QryTpCode": "2" } });
            let pages = match transport
                .collect_paginated_pages(KR_BALANCE_PATH, &bal_body, clock, deadline)
                .await
            {
                Observed::Known(p) => p,
                Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
            };
            let dep_body = json!({ "In": {} });
            let dep_obj = match transport
                .post_single_page_read(KR_DEPOSIT_PATH, &dep_body, deadline)
                .await
            {
                Ok(map) => map,
                Err(reason) => return Ok(Observed::Unknown { reason }),
            };
            let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
            Ok(parse_kr_balance_pair(&pages.items, &dep_obj, observed_at))
        }
        Market::Us => {
            let body = us_balance_body();
            let pages = match transport
                .collect_paginated_pages(US_BALANCE_PATH, &body, clock, deadline)
                .await
            {
                Observed::Known(p) => p,
                Observed::Unknown { reason } => return Ok(Observed::Unknown { reason }),
            };
            Ok(parse_us_balance_pages(&pages.items, pages.last_observed_at))
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

pub(crate) async fn fetch_orderable_quantity<C: Clock + ?Sized>(
    transport: &DbfiTransport,
    scope: &Scope,
    query: &DbfiOrderableQuery,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<DbfiOrderableSnapshot>, ConnectorError> {
    validate_dbfi_read_scope(scope, transport.allow_overseas)?;
    let norm_sym = normalize_input_symbol(scope.market, &query.symbol)
        .ok_or_else(|| ConnectorError::unsupported("dbfi_invalid_symbol"))?;
    let expected_ccy = currency_for_market(scope.market).map_err(ConnectorError::invalid_config)?;
    if query.price.currency() != &expected_ccy {
        return Err(ConnectorError::unsupported("unsupported_currency"));
    }
    let price_dec = parse_strict_decimal(&query.price.amount())
        .ok_or_else(|| ConnectorError::invalid_config("dbfi_invalid_orderable_price"))?;
    let side_code = match query.side {
        OrderSide::Sell => "1",
        OrderSide::Buy => "2",
    };
    let is_integrated = query.is_integrated.unwrap_or(transport.is_integrated);
    let (path, body) = build_orderable_wire(
        transport,
        scope.market,
        query,
        &norm_sym,
        side_code,
        price_dec,
    )?;
    let obj = match transport.post_single_page_read(path, &body, deadline).await {
        Ok(map) => map,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    Ok(parse_orderable_response(
        &obj,
        scope.market,
        &norm_sym,
        query.side,
        is_integrated,
        observed_at,
    ))
}

fn build_orderable_wire(
    transport: &DbfiTransport,
    market: Market,
    query: &DbfiOrderableQuery,
    norm_sym: &str,
    side_code: &'static str,
    price_dec: Decimal,
) -> Result<(&'static str, Value), ConnectorError> {
    match market {
        Market::Kr => {
            if price_dec < Decimal::ZERO || !price_dec.fract().is_zero() {
                return Err(ConnectorError::invalid_config(
                    "dbfi_kr_price_must_be_non_negative_whole_won",
                ));
            }
            let whole = u64::try_from(price_dec)
                .map_err(|_| ConnectorError::invalid_config("dbfi_kr_price_overflow"))?;
            let isu_no = format!("A{norm_sym}");
            Ok((
                KR_ABLE_QTY_PATH,
                json!({ "In": { "BnsTpCode": side_code, "IsuNo": isu_no, "OrdPrc": whole } }),
            ))
        }
        Market::Us => {
            let _venue = resolve_us_venue(transport.us_venue, query.us_venue)?;
            if price_dec <= Decimal::ZERO {
                return Err(ConnectorError::invalid_config(
                    "dbfi_us_orderable_price_must_be_positive",
                ));
            }
            Ok((
                US_ABLE_QTY_PATH,
                json!({
                    "In": {
                        "TrxTpCode": side_code,
                        "AstkIsuNo": norm_sym,
                        "AstkOrdPrc": price_dec.normalize().to_string(),
                        "WonFcurrTpCode": "2",
                    }
                }),
            ))
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

fn validate_quote_instrument(
    transport: &DbfiTransport,
    scope: &Scope,
    instrument: &Instrument,
) -> Result<(&'static str, &'static str), ConnectorError> {
    validate_dbfi_read_scope(scope, transport.allow_overseas)?;
    if instrument.market != scope.market {
        return Err(ConnectorError::unsupported("unsupported_market"));
    }
    if instrument.product != Product::Spot {
        return Err(ConnectorError::unsupported("unsupported_product"));
    }
    if instrument.asset_class != AssetClass::Equity {
        return Err(ConnectorError::unsupported("unsupported_asset_class"));
    }
    match scope.market {
        Market::Kr => {
            if instrument.exchange != "KRX" {
                return Err(ConnectorError::unsupported("unsupported_exchange"));
            }
            if instrument.currency.as_str() != "KRW" {
                return Err(ConnectorError::unsupported("unsupported_currency"));
            }
            if instrument.symbol.len() != 6
                || !instrument.symbol.bytes().all(|b| b.is_ascii_digit())
            {
                return Err(ConnectorError::unsupported("invalid_kr_stock_symbol"));
            }
            Ok((KR_QUOTE_PATH, "UJ"))
        }
        Market::Us => {
            if instrument.currency.as_str() != "USD" {
                return Err(ConnectorError::unsupported("unsupported_currency"));
            }
            if !is_valid_us_symbol(&instrument.symbol) {
                return Err(ConnectorError::unsupported("invalid_us_stock_symbol"));
            }
            let req_venue = DbfiUsVenue::parse_exchange(&instrument.exchange)
                .ok_or_else(|| ConnectorError::unsupported("dbfi_us_venue_required"))?;
            let venue = resolve_us_venue(transport.us_venue, Some(req_venue))?;
            Ok((US_QUOTE_PATH, venue.as_quote_market_code()))
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

pub(crate) fn us_balance_body() -> Value {
    json!({
        "In": {
            "TrxTpCode": "2",
            "CmsnTpCode": "1",
            "WonFcurrTpCode": "2",
            "DpntBalTpCode": "0",
        }
    })
}
