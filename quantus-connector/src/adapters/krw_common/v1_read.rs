//! Shared KRW-v1 public market-data fetch helpers for Upbit and Bithumb.
use std::collections::BTreeSet;

use qb_http_client::header::HeaderMap;
use qb_types::time::{Clock, Deadline};

use crate::{
    adapters::krw_common::{
        auth::url_encode_params,
        env::validate_krw_read_scope,
        errors::{unwrap_krw_v1_response, KrwV1ErrorPolicy, KrwWireError},
        http::{format_target, KrwHttpTransport},
        idempotency::parse_canonical_spot_symbol,
        json::KrwJson,
        order::KrwTimeframe,
        tick::KrwMarket,
        v1_parse::{
            parse_v1_candle, parse_v1_orderbook, parse_v1_public_trade, parse_v1_ticker,
            row_market_matches,
        },
        KrwCandle, KrwObserved, KrwOrderBook, KrwPublicTrade, KrwQuote, KrwScope,
    },
    core::ConnectorError,
};

const MAX_CANDLE_COUNT: usize = 200;

pub(crate) async fn v1_public_get(
    transport: &KrwHttpTransport,
    policy: KrwV1ErrorPolicy,
    scope: &KrwScope,
    target: &str,
    deadline: Deadline,
) -> Result<Result<KrwJson, KrwWireError>, ConnectorError> {
    match transport
        .send_read(scope.mode, target, HeaderMap::new(), deadline)
        .await?
    {
        Ok(resp) => {
            Ok(
                unwrap_krw_v1_response(policy, resp.status, &resp.headers, &resp.body, false)
                    .map_err(|e| *e),
            )
        }
        Err(err) => Ok(Err(err)),
    }
}

pub(crate) fn v1_unknown_200<T>(policy: KrwV1ErrorPolicy, suffix: &str) -> KrwObserved<T> {
    KrwObserved::Unknown {
        error: KrwWireError::unknown(
            policy.venue,
            Some(200),
            format!("{}_{suffix}", policy.venue.as_wire_str()),
        ),
    }
}

pub(crate) fn filter_markets(markets: Vec<KrwMarket>, symbols: Option<&[&str]>) -> Vec<KrwMarket> {
    let Some(wanted) = symbols else {
        return markets;
    };
    let set: BTreeSet<&str> = wanted.iter().copied().collect();
    markets
        .into_iter()
        .filter(|m| set.contains(m.symbol.as_str()))
        .collect()
}

pub(crate) async fn fetch_v1_ticker<C: Clock + ?Sized>(
    transport: &KrwHttpTransport,
    policy: KrwV1ErrorPolicy,
    scope: &KrwScope,
    symbol: &str,
    clock: &C,
    deadline: Deadline,
) -> Result<KrwObserved<KrwQuote>, ConnectorError> {
    validate_krw_read_scope(policy.venue, scope)?;
    let sym = parse_canonical_spot_symbol(symbol).map_err(ConnectorError::invalid_config)?;
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let native = sym.to_krw_v1_native();
    let target = format_target("/v1/ticker", &url_encode_params(&[("markets", &native)]));
    let payload = match v1_public_get(transport, policy, scope, &target, deadline).await? {
        Ok(val) => val,
        Err(error) => return Ok(KrwObserved::Unknown { error }),
    };
    let Some(first) = payload.as_array().and_then(|arr| arr.first()) else {
        return Ok(v1_unknown_200(policy, "empty_ticker"));
    };
    match parse_v1_ticker(policy.venue, first, observed_at) {
        Ok(quote) if quote.symbol != sym.canonical => {
            Ok(v1_unknown_200(policy, "ticker_market_mismatch"))
        }
        Ok(quote) => Ok(KrwObserved::Known(quote)),
        Err(reason) => Ok(v1_unknown_200(policy, &reason)),
    }
}

pub(crate) async fn fetch_v1_order_book<C: Clock + ?Sized>(
    transport: &KrwHttpTransport,
    policy: KrwV1ErrorPolicy,
    scope: &KrwScope,
    symbol: &str,
    limit: usize,
    clock: &C,
    deadline: Deadline,
) -> Result<KrwObserved<KrwOrderBook>, ConnectorError> {
    validate_krw_read_scope(policy.venue, scope)?;
    let sym = parse_canonical_spot_symbol(symbol).map_err(ConnectorError::invalid_config)?;
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let native = sym.to_krw_v1_native();
    let target = format_target("/v1/orderbook", &url_encode_params(&[("markets", &native)]));
    let payload = match v1_public_get(transport, policy, scope, &target, deadline).await? {
        Ok(val) => val,
        Err(error) => return Ok(KrwObserved::Unknown { error }),
    };
    let Some(first) = payload.as_array().and_then(|arr| arr.first()) else {
        return Ok(v1_unknown_200(policy, "empty_orderbook"));
    };
    if !row_market_matches(first, &sym.canonical) {
        return Ok(v1_unknown_200(policy, "orderbook_market_mismatch"));
    }
    match parse_v1_orderbook(policy.venue, &sym.canonical, first, limit, observed_at) {
        Ok(book) => Ok(KrwObserved::Known(book)),
        Err(reason) => Ok(v1_unknown_200(policy, &reason)),
    }
}

pub(crate) struct V1CandleQuery<'a> {
    pub(crate) symbol: &'a str,
    pub(crate) timeframe: KrwTimeframe,
    pub(crate) since_ms: Option<i64>,
    pub(crate) until_ms: Option<i64>,
    pub(crate) limit: usize,
    pub(crate) format_to: fn(i64) -> Option<String>,
}

pub(crate) async fn fetch_v1_candles<C: Clock + ?Sized>(
    transport: &KrwHttpTransport,
    policy: KrwV1ErrorPolicy,
    scope: &KrwScope,
    query: V1CandleQuery<'_>,
    clock: &C,
    deadline: Deadline,
) -> Result<KrwObserved<Vec<KrwCandle>>, ConnectorError> {
    validate_krw_read_scope(policy.venue, scope)?;
    let sym = parse_canonical_spot_symbol(query.symbol).map_err(ConnectorError::invalid_config)?;
    let _now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let count = query.limit.clamp(1, MAX_CANDLE_COUNT);
    let native = sym.to_krw_v1_native();
    let count_s = count.to_string();
    let to_opt = compute_v1_to(
        query.timeframe,
        query.since_ms,
        query.until_ms,
        count,
        query.format_to,
    )?;
    let mut params = vec![("market", native.as_str()), ("count", count_s.as_str())];
    if let Some(to_val) = to_opt.as_deref() {
        params.push(("to", to_val));
    }
    let path = format!("/v1/candles/{}", query.timeframe.v1_candle_suffix());
    let target = format_target(&path, &url_encode_params(&params));
    let payload = match v1_public_get(transport, policy, scope, &target, deadline).await? {
        Ok(val) => val,
        Err(error) => return Ok(KrwObserved::Unknown { error }),
    };
    let Some(rows) = payload.as_array() else {
        return Ok(v1_unknown_200(policy, "candles_not_array"));
    };
    let mut candles = Vec::with_capacity(rows.len());
    for row in rows {
        if !row_market_matches(row, &sym.canonical) {
            return Ok(v1_unknown_200(policy, "candle_market_mismatch"));
        }
        match parse_v1_candle(row) {
            Ok(c) => candles.push(c),
            Err(reason) => return Ok(v1_unknown_200(policy, &reason)),
        }
    }
    candles.sort_by_key(|c| c.timestamp_ms);
    Ok(KrwObserved::Known(candles))
}

pub(crate) async fn fetch_v1_public_trades<C: Clock + ?Sized>(
    transport: &KrwHttpTransport,
    policy: KrwV1ErrorPolicy,
    scope: &KrwScope,
    symbol: &str,
    limit: usize,
    clock: &C,
    deadline: Deadline,
) -> Result<KrwObserved<Vec<KrwPublicTrade>>, ConnectorError> {
    validate_krw_read_scope(policy.venue, scope)?;
    let sym = parse_canonical_spot_symbol(symbol).map_err(ConnectorError::invalid_config)?;
    let _now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let native = sym.to_krw_v1_native();
    let count_s = limit.max(1).to_string();
    let target = format_target(
        "/v1/trades/ticks",
        &url_encode_params(&[("market", &native), ("count", &count_s)]),
    );
    let payload = match v1_public_get(transport, policy, scope, &target, deadline).await? {
        Ok(val) => val,
        Err(error) => return Ok(KrwObserved::Unknown { error }),
    };
    let Some(rows) = payload.as_array() else {
        return Ok(v1_unknown_200(policy, "trades_not_array"));
    };
    let mut trades = Vec::with_capacity(rows.len());
    for row in rows {
        if !row_market_matches(row, &sym.canonical) {
            return Ok(v1_unknown_200(policy, "trade_market_mismatch"));
        }
        match parse_v1_public_trade(&sym.canonical, row) {
            Ok(t) => trades.push(t),
            Err(reason) => return Ok(v1_unknown_200(policy, &reason)),
        }
    }
    Ok(KrwObserved::Known(trades))
}

fn compute_v1_to(
    timeframe: KrwTimeframe,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
    count: usize,
    formatter: fn(i64) -> Option<String>,
) -> Result<Option<String>, ConnectorError> {
    let target_ms = if let Some(u) = until_ms {
        Some(u.checked_add(1).ok_or(ConnectorError::ClockFailure)?)
    } else if let Some(s) = since_ms {
        let bars = i64::try_from(count)
            .map_err(|_| ConnectorError::invalid_config("invalid_candle_limit"))?;
        let span = bars
            .checked_mul(timeframe.duration_ms())
            .ok_or(ConnectorError::ClockFailure)?;
        Some(s.checked_add(span).ok_or(ConnectorError::ClockFailure)?)
    } else {
        None
    };
    match target_ms {
        Some(ms) => Ok(Some(formatter(ms).ok_or(ConnectorError::ClockFailure)?)),
        None => Ok(None),
    }
}
