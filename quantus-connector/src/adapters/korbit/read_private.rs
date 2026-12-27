//! Private authenticated read endpoints for Korbit v2 (`/v2/balance`, `/v2/orders`, `/v2/openOrders`, `/v2/myTrades`).
use qb_types::time::{Clock, Deadline};

use crate::{
    adapters::{
        korbit::{
            parse_private::{parse_korbit_balances, parse_korbit_my_trade, parse_korbit_order},
            read::{korbit_unknown_200, KorbitReadClient},
        },
        krw_common::{
            env::validate_krw_read_scope,
            errors::{KrwErrorKind, KrwWireError},
            idempotency::{
                is_valid_exchange_order_id, is_valid_korbit_client_order_id,
                parse_canonical_spot_symbol,
            },
            json::KrwJson,
            order::{KrwMyTrade, KrwOrderLookup, KrwOrderSnapshot},
            KrwBalanceSnapshot, KrwObserved, KrwScope, KrwVenue,
        },
    },
    core::ConnectorError,
};

pub(crate) async fn fetch_korbit_balances<C: Clock + ?Sized>(
    client: &KorbitReadClient,
    scope: &KrwScope,
    clock: &C,
    deadline: Deadline,
) -> Result<KrwObserved<KrwBalanceSnapshot>, ConnectorError> {
    validate_krw_read_scope(KrwVenue::Korbit, scope)?;
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let data = match client
        .private_get(scope, "/v2/balance", &[], observed_at, deadline)
        .await?
    {
        Ok(val) => val,
        Err(error) => return Ok(KrwObserved::Unknown { error }),
    };
    match parse_korbit_balances(&data, observed_at) {
        Ok(bal) => Ok(KrwObserved::Known(bal)),
        Err(reason) => Ok(korbit_unknown_200(&format!("korbit_{reason}"))),
    }
}

pub(crate) async fn fetch_korbit_order<C: Clock + ?Sized>(
    client: &KorbitReadClient,
    scope: &KrwScope,
    lookup: &KrwOrderLookup,
    clock: &C,
    deadline: Deadline,
) -> Result<KrwObserved<KrwOrderSnapshot>, ConnectorError> {
    validate_krw_read_scope(KrwVenue::Korbit, scope)?;
    let sym =
        parse_canonical_spot_symbol(&lookup.symbol).map_err(ConnectorError::invalid_config)?;
    let key_param = match resolve_korbit_lookup_param(lookup) {
        Ok(pair) => pair,
        Err(error) => return Ok(KrwObserved::Unknown { error: *error }),
    };
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let native = sym.to_korbit_native();
    let params = [("symbol", native.as_str()), key_param];
    let data = match client
        .private_get(scope, "/v2/orders", &params, observed_at, deadline)
        .await?
    {
        Ok(val) => val,
        Err(error) => return Ok(KrwObserved::Unknown { error }),
    };
    // The order id is always echoed; a client id only has to agree when it is present.
    let (key, wanted) = key_param;
    let echoed = data.get(key).and_then(KrwJson::as_scalar_str);
    if echoed != Some(wanted) && (key == "orderId" || echoed.is_some()) {
        return Ok(korbit_unknown_200("korbit_lookup_mismatch"));
    }
    Ok(known_or_unknown(parse_korbit_order(
        &sym.canonical,
        &data,
        observed_at,
    )))
}

pub(crate) async fn fetch_korbit_open_orders<C: Clock + ?Sized>(
    client: &KorbitReadClient,
    scope: &KrwScope,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<KrwObserved<Vec<KrwOrderSnapshot>>, ConnectorError> {
    validate_krw_read_scope(KrwVenue::Korbit, scope)?;
    let raw_sym = symbol
        .ok_or_else(|| ConnectorError::unsupported("korbit_fetch_open_orders_requires_symbol"))?;
    let sym = parse_canonical_spot_symbol(raw_sym).map_err(ConnectorError::invalid_config)?;
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let native = sym.to_korbit_native();
    let data = match client
        .private_get(
            scope,
            "/v2/openOrders",
            &[("symbol", &native)],
            observed_at,
            deadline,
        )
        .await?
    {
        Ok(val) => val,
        Err(error) => return Ok(KrwObserved::Unknown { error }),
    };
    let Some(rows) = data.as_array() else {
        return Ok(korbit_unknown_200("korbit_open_orders_not_array"));
    };
    Ok(known_or_unknown(
        rows.iter()
            .map(|r| parse_korbit_order(&sym.canonical, r, observed_at))
            .collect(),
    ))
}

pub(crate) async fn fetch_korbit_my_trades<C: Clock + ?Sized>(
    client: &KorbitReadClient,
    scope: &KrwScope,
    symbol: Option<&str>,
    since_ms: Option<i64>,
    limit: Option<usize>,
    clock: &C,
    deadline: Deadline,
) -> Result<KrwObserved<Vec<KrwMyTrade>>, ConnectorError> {
    validate_krw_read_scope(KrwVenue::Korbit, scope)?;
    let raw_sym = symbol
        .ok_or_else(|| ConnectorError::unsupported("korbit_fetch_my_trades_requires_symbol"))?;
    let sym = parse_canonical_spot_symbol(raw_sym).map_err(ConnectorError::invalid_config)?;
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let native = sym.to_korbit_native();
    let limit_s = limit.unwrap_or(100).max(1).to_string();
    let start_s = since_ms.map(|v| v.to_string());
    let mut params = vec![("symbol", native.as_str()), ("limit", limit_s.as_str())];
    if let Some(s) = start_s.as_deref() {
        params.push(("startTime", s));
    }
    let data = match client
        .private_get(scope, "/v2/myTrades", &params, observed_at, deadline)
        .await?
    {
        Ok(val) => val,
        Err(error) => return Ok(KrwObserved::Unknown { error }),
    };
    let Some(rows) = data.as_array() else {
        return Ok(korbit_unknown_200("korbit_my_trades_not_array"));
    };
    Ok(known_or_unknown(
        rows.iter()
            .map(|r| parse_korbit_my_trade(&sym.canonical, r))
            .collect(),
    ))
}

fn known_or_unknown<T>(parsed: Result<T, String>) -> KrwObserved<T> {
    match parsed {
        Ok(value) => KrwObserved::Known(value),
        Err(reason) => korbit_unknown_200(&format!("korbit_{reason}")),
    }
}

fn resolve_korbit_lookup_param(
    lookup: &KrwOrderLookup,
) -> Result<(&'static str, &str), Box<KrwWireError>> {
    let oid = lookup.order_id.as_deref().filter(|s| !s.is_empty());
    let cid = lookup.client_order_id.as_deref().filter(|s| !s.is_empty());
    match (oid, cid) {
        (Some(id), None) if is_valid_exchange_order_id(id) => Ok(("orderId", id)),
        (Some(_), None) => Err(Box::new(invalid_order_err(
            "korbit_invalid_order_id",
            "invalid orderId",
        ))),
        (None, Some(id)) if is_valid_korbit_client_order_id(id) => Ok(("clientOrderId", id)),
        (None, Some(_)) => Err(Box::new(invalid_order_err(
            "invalid_korbit_client_order_id",
            "client_order_id must match [0-9a-zA-Z.:_-]{1,36}",
        ))),
        (None, None) | (Some(_), Some(_)) => Err(Box::new(invalid_order_err(
            "korbit_lookup_requires_exactly_one_key",
            "Provide exactly one of order_id or client_order_id",
        ))),
    }
}

fn invalid_order_err(code: &str, message: &str) -> KrwWireError {
    KrwWireError {
        exchange: KrwVenue::Korbit,
        status: None,
        kind: KrwErrorKind::InvalidOrder,
        code: Some(code.to_owned()),
        message: message.to_owned(),
        raw_body: None,
        retry_after_secs: None,
        reason: code.to_owned(),
    }
}

pub(crate) async fn fetch_korbit_candles<C: Clock + ?Sized>(
    client: &KorbitReadClient,
    scope: &KrwScope,
    symbol: &str,
    timeframe: crate::adapters::krw_common::order::KrwTimeframe,
    window: crate::adapters::krw_common::order::KrwCandleWindow,
    clock: &C,
    deadline: Deadline,
) -> Result<KrwObserved<Vec<crate::adapters::krw_common::KrwCandle>>, ConnectorError> {
    validate_krw_read_scope(KrwVenue::Korbit, scope)?;
    let sym = parse_canonical_spot_symbol(symbol).map_err(ConnectorError::invalid_config)?;
    let _now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let native = sym.to_korbit_native();
    let limit_s = window.limit.clamp(1, 200).to_string();
    let start_s = window.since_ms.map(|v| v.to_string());
    let end_s = window.until_ms.map(|v| v.to_string());
    let mut params = vec![
        ("symbol", native.as_str()),
        ("interval", timeframe.korbit_interval()),
        ("limit", limit_s.as_str()),
    ];
    if let Some(s) = start_s.as_deref() {
        params.push(("start", s));
    }
    if let Some(e) = end_s.as_deref() {
        params.push(("end", e));
    }
    let target = crate::adapters::krw_common::http::format_target(
        "/v2/candles",
        &crate::adapters::krw_common::auth::url_encode_params(&params),
    );
    let data = match client.public_get(scope, &target, deadline).await? {
        Ok(val) => val,
        Err(error) => return Ok(KrwObserved::Unknown { error }),
    };
    let Some(rows) = data.as_array() else {
        return Ok(korbit_unknown_200("korbit_candles_not_array"));
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        match crate::adapters::korbit::parse::parse_korbit_candle(row) {
            Ok(c) => out.push(c),
            Err(reason) => return Ok(korbit_unknown_200(&format!("korbit_{reason}"))),
        }
    }
    Ok(KrwObserved::Known(out))
}

pub(crate) async fn fetch_korbit_public_trades<C: Clock + ?Sized>(
    client: &KorbitReadClient,
    scope: &KrwScope,
    symbol: &str,
    limit: usize,
    clock: &C,
    deadline: Deadline,
) -> Result<KrwObserved<Vec<crate::adapters::krw_common::KrwPublicTrade>>, ConnectorError> {
    validate_krw_read_scope(KrwVenue::Korbit, scope)?;
    let sym = parse_canonical_spot_symbol(symbol).map_err(ConnectorError::invalid_config)?;
    let _now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let native = sym.to_korbit_native();
    let limit_s = limit.max(1).to_string();
    let target = crate::adapters::krw_common::http::format_target(
        "/v2/trades",
        &crate::adapters::krw_common::auth::url_encode_params(&[
            ("symbol", &native),
            ("limit", &limit_s),
        ]),
    );
    let data = match client.public_get(scope, &target, deadline).await? {
        Ok(val) => val,
        Err(error) => return Ok(KrwObserved::Unknown { error }),
    };
    let Some(rows) = data.as_array() else {
        return Ok(korbit_unknown_200("korbit_trades_not_array"));
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        match crate::adapters::korbit::parse::parse_korbit_public_trade(&sym.canonical, row) {
            Ok(t) => out.push(t),
            Err(reason) => return Ok(korbit_unknown_200(&format!("korbit_{reason}"))),
        }
    }
    Ok(KrwObserved::Known(out))
}
