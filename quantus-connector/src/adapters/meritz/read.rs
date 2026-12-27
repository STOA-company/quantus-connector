//! Read-only Meritz KR/US quotes and top-of-book order books (crossed spread cleared).
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Currency, Observed, Price,
};
use rust_decimal::Decimal;
use serde_json::{Map, Value};

use crate::{
    adapters::meritz::{
        env::{resolve_us_venue, validate_kr_exchange, validate_meritz_read_scope, MeritzUsVenue},
        http::MeritzTransport,
        parse::{
            currency_for_market, decimal_to_price, normalize_input_symbol,
            parse_non_negative_decimal, parse_optional_positive_price,
        },
        types::{MeritzQuoteSnapshot, MeritzTradingStatus},
    },
    core::{ConnectorError, Instrument, Market, Quote, Scope, Venue},
};

struct QuoteBuildCtx<'a> {
    scope: &'a Scope,
    symbol: &'a str,
    currency: &'a Currency,
    observed_at: UtcInstant,
}

pub(crate) async fn fetch_quote<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    scope: &Scope,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Quote>, ConnectorError> {
    match fetch_quote_snapshot(transport, scope, instrument, clock, deadline).await? {
        Observed::Known(snap) => Ok(Observed::Known(snap.quote)),
        Observed::Unknown { reason } => Ok(Observed::Unknown { reason }),
    }
}

pub(crate) async fn fetch_quote_snapshot<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    scope: &Scope,
    instrument: &Instrument,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<MeritzQuoteSnapshot>, ConnectorError> {
    validate_meritz_read_scope(scope, transport.allow_overseas)?;
    if instrument.market != scope.market || instrument.product != scope.product {
        return Err(ConnectorError::unsupported("instrument_scope_mismatch"));
    }
    let norm_symbol = normalize_input_symbol(scope.market, &instrument.symbol)
        .ok_or_else(|| ConnectorError::unsupported("meritz_invalid_symbol"))?;
    let expected_ccy = currency_for_market(scope.market).map_err(ConnectorError::invalid_config)?;
    if instrument.currency != expected_ccy {
        return Err(ConnectorError::unsupported("meritz_currency_mismatch"));
    }
    match scope.market {
        Market::Kr => {
            validate_kr_exchange(&instrument.exchange)?;
            fetch_kr_quote(
                transport,
                scope,
                &norm_symbol,
                &expected_ccy,
                clock,
                deadline,
            )
            .await
        }
        Market::Us => {
            let inst_venue = MeritzUsVenue::parse_exchange(&instrument.exchange)
                .ok_or_else(|| ConnectorError::unsupported("meritz_invalid_us_exchange"))?;
            let venue = resolve_us_venue(transport.us_venue, Some(inst_venue))?;
            fetch_us_quote(
                transport,
                scope,
                venue,
                &norm_symbol,
                &expected_ccy,
                clock,
                deadline,
            )
            .await
        }
        Market::Crypto => Err(ConnectorError::unsupported("unsupported_market")),
    }
}

async fn fetch_kr_quote<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    scope: &Scope,
    code: &str,
    krw: &Currency,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<MeritzQuoteSnapshot>, ConnectorError> {
    let params = [("mrkt_div_code", "J".to_owned()), ("iscd", code.to_owned())];
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let price_env = match transport
        .get_read_object("/market/v1/prices", &params, now, deadline)
        .await
    {
        Ok(obj) => obj,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let book_now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let book_env = match transport
        .get_read_object("/market/v1/orderbook", &params, book_now, deadline)
        .await
    {
        Ok(obj) => obj,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let ctx = QuoteBuildCtx {
        scope,
        symbol: code,
        currency: krw,
        observed_at,
    };
    Ok(parse_kr_quote_snapshot(&ctx, &price_env, &book_env))
}

async fn fetch_us_quote<C: Clock + ?Sized>(
    transport: &MeritzTransport,
    scope: &Scope,
    venue: MeritzUsVenue,
    symbol: &str,
    usd: &Currency,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<MeritzQuoteSnapshot>, ConnectorError> {
    let params = [
        ("mrkt_div_code", "OV".to_owned()),
        ("mrkt_cls_code", venue.as_quote_code().to_owned()),
        ("iscd", symbol.to_owned()),
        ("dely_rltm_cls_code", "0".to_owned()),
    ];
    let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let price_env = match transport
        .get_read_object("/market/v1/overseas/prices", &params, now, deadline)
        .await
    {
        Ok(obj) => obj,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let book_now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let book_env = match transport
        .get_read_object("/market/v1/overseas/orderbook", &params, book_now, deadline)
        .await
    {
        Ok(obj) => obj,
        Err(reason) => return Ok(Observed::Unknown { reason }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let ctx = QuoteBuildCtx {
        scope,
        symbol,
        currency: usd,
        observed_at,
    };
    Ok(parse_us_quote_snapshot(&ctx, &price_env, &book_env))
}

fn parse_kr_quote_snapshot(
    ctx: &QuoteBuildCtx<'_>,
    price_env: &Map<String, Value>,
    book_env: &Map<String, Value>,
) -> Observed<MeritzQuoteSnapshot> {
    match parse_kr_quote_inner(ctx, price_env, book_env) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_kr_quote_inner(
    ctx: &QuoteBuildCtx<'_>,
    price_env: &Map<String, Value>,
    book_env: &Map<String, Value>,
) -> Result<MeritzQuoteSnapshot, String> {
    let row = price_env
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| "meritz_kr_quote_missing_data".to_owned())?;
    let book = book_env
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| "meritz_kr_book_missing_data".to_owned())?;
    let last_dec = parse_non_negative_decimal(row.get("stck_prpr"), "stck_prpr")?;
    if last_dec <= Decimal::ZERO {
        return Err("meritz_kr_non_positive_stck_prpr".to_owned());
    }
    let last_price = decimal_to_price(last_dec, ctx.currency, "stck_prpr")?;
    let prev_close = parse_optional_positive_price(row.get("sdpr"), ctx.currency, "sdpr")?;
    let (limit_up, limit_down) = parse_kr_bands(row, last_dec, ctx.currency)?;
    let (bid, ask) = parse_spread(book.get("bidp"), book.get("askp"), ctx.currency)?;
    let trading_status = match row.get("tmpr_susp_yn").and_then(Value::as_str) {
        Some("Y") => MeritzTradingStatus::Halted,
        _ => MeritzTradingStatus::Unknown,
    };
    Ok(MeritzQuoteSnapshot {
        quote: Quote {
            provider: Venue::Meritz,
            market: ctx.scope.market,
            product: ctx.scope.product,
            symbol: ctx.symbol.to_owned(),
            price: last_price,
            observed_at: ctx.observed_at,
        },
        bid,
        ask,
        prev_close,
        limit_up,
        limit_down,
        trading_status,
    })
}

fn parse_us_quote_snapshot(
    ctx: &QuoteBuildCtx<'_>,
    price_env: &Map<String, Value>,
    book_env: &Map<String, Value>,
) -> Observed<MeritzQuoteSnapshot> {
    match parse_us_quote_inner(ctx, price_env, book_env) {
        Ok(snap) => Observed::Known(snap),
        Err(reason) => Observed::Unknown { reason },
    }
}

fn parse_us_quote_inner(
    ctx: &QuoteBuildCtx<'_>,
    price_env: &Map<String, Value>,
    book_env: &Map<String, Value>,
) -> Result<MeritzQuoteSnapshot, String> {
    let row = price_env
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| "meritz_us_quote_missing_data".to_owned())?;
    let book = book_env
        .get("data")
        .and_then(Value::as_object)
        .ok_or_else(|| "meritz_us_book_missing_data".to_owned())?;
    let last_dec = parse_non_negative_decimal(row.get("prpr"), "prpr")?;
    if last_dec <= Decimal::ZERO {
        return Err("meritz_us_non_positive_prpr".to_owned());
    }
    let last_price = decimal_to_price(last_dec, ctx.currency, "prpr")?;
    let prev_close =
        parse_optional_positive_price(row.get("prdy_clpr"), ctx.currency, "prdy_clpr")?;
    let (bid, ask) = parse_spread(book.get("bidp1"), book.get("askp1"), ctx.currency)?;
    Ok(MeritzQuoteSnapshot {
        quote: Quote {
            provider: Venue::Meritz,
            market: ctx.scope.market,
            product: ctx.scope.product,
            symbol: ctx.symbol.to_owned(),
            price: last_price,
            observed_at: ctx.observed_at,
        },
        bid,
        ask,
        prev_close,
        limit_up: None,
        limit_down: None,
        trading_status: MeritzTradingStatus::Unknown,
    })
}

fn parse_kr_bands(
    row: &Map<String, Value>,
    last: Decimal,
    krw: &Currency,
) -> Result<(Option<Price>, Option<Price>), String> {
    let upper = parse_optional_positive_price(row.get("mxpr"), krw, "mxpr")?;
    let lower = parse_optional_positive_price(row.get("llam"), krw, "llam")?;
    match (upper, lower) {
        (Some(u), Some(l)) => {
            let u_dec = parse_non_negative_decimal(row.get("mxpr"), "mxpr")?;
            let l_dec = parse_non_negative_decimal(row.get("llam"), "llam")?;
            if l_dec <= last && last <= u_dec {
                Ok((Some(u), Some(l)))
            } else {
                Ok((None, None))
            }
        }
        _ => Ok((None, None)),
    }
}

fn parse_spread(
    raw_bid: Option<&Value>,
    raw_ask: Option<&Value>,
    currency: &Currency,
) -> Result<(Option<Price>, Option<Price>), String> {
    let bid = parse_optional_positive_price(raw_bid, currency, "bid")?;
    let ask = parse_optional_positive_price(raw_ask, currency, "ask")?;
    if let (Some(_), Some(_)) = (&bid, &ask) {
        let bid_dec = parse_non_negative_decimal(raw_bid, "bid")?;
        let ask_dec = parse_non_negative_decimal(raw_ask, "ask")?;
        if bid_dec > ask_dec {
            return Ok((None, None));
        }
    }
    Ok((bid, ask))
}
