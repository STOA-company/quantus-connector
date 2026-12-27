//! Private query helpers for `UpbitReadClient`.
use crate::{
    adapters::krw_common::{
        errors::{KrwErrorKind, KrwWireError},
        idempotency::{
            is_valid_exchange_order_id, is_valid_upbit_identifier, parse_canonical_spot_symbol,
            parse_krw_v1_native_symbol,
        },
        json::KrwJson,
        order::KrwOrderLookup,
        KrwVenue,
    },
    core::ConnectorError,
};

pub(crate) fn opt_native(symbol: Option<&str>) -> Result<Option<String>, ConnectorError> {
    match symbol {
        Some(s) => Ok(Some(
            parse_canonical_spot_symbol(s)
                .map_err(ConnectorError::invalid_config)?
                .to_krw_v1_native(),
        )),
        None => Ok(None),
    }
}

pub(crate) fn row_canonical_symbol(row: &KrwJson) -> String {
    let market = row.get("market").and_then(KrwJson::as_str).unwrap_or("");
    parse_krw_v1_native_symbol(market)
        .map(|p| p.canonical)
        .unwrap_or_else(|_| market.to_owned())
}

pub(crate) fn resolve_upbit_lookup_param(
    lookup: &KrwOrderLookup,
) -> Result<(&'static str, &str), Box<KrwWireError>> {
    let oid = lookup.order_id.as_deref().filter(|s| !s.is_empty());
    let cid = lookup.client_order_id.as_deref().filter(|s| !s.is_empty());
    match (oid, cid) {
        (Some(id), None) if is_valid_exchange_order_id(id) => Ok(("uuid", id)),
        (Some(_), None) => Err(Box::new(invalid_order_err(
            "upbit_invalid_order_id",
            "invalid uuid",
        ))),
        (None, Some(id)) if is_valid_upbit_identifier(id) => Ok(("identifier", id)),
        (None, Some(_)) => Err(Box::new(invalid_order_err(
            "invalid_upbit_identifier",
            "client_order_id must be 1-64 characters of A-Z a-z 0-9 - _ .",
        ))),
        (None, None) | (Some(_), Some(_)) => Err(Box::new(invalid_order_err(
            "upbit_lookup_requires_exactly_one_key",
            "Provide exactly one of order_id or client_order_id",
        ))),
    }
}

fn invalid_order_err(code: &str, message: &str) -> KrwWireError {
    KrwWireError {
        exchange: KrwVenue::Upbit,
        status: None,
        kind: KrwErrorKind::InvalidOrder,
        code: Some(code.to_owned()),
        message: message.to_owned(),
        raw_body: None,
        retry_after_secs: None,
        reason: code.to_owned(),
    }
}

pub(crate) async fn fetch_upbit_orders<C: qb_types::time::Clock + ?Sized>(
    client: &crate::adapters::upbit::read::UpbitReadClient,
    scope: &crate::adapters::krw_common::KrwScope,
    symbol: Option<&str>,
    closed: bool,
    clock: &C,
    deadline: qb_types::time::Deadline,
) -> Result<
    crate::adapters::krw_common::KrwObserved<
        Vec<crate::adapters::krw_common::order::KrwOrderSnapshot>,
    >,
    ConnectorError,
> {
    crate::adapters::krw_common::env::validate_krw_read_scope(KrwVenue::Upbit, scope)?;
    let native_opt = opt_native(symbol)?;
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let (path, mut params) = if closed {
        ("/v1/orders/closed", vec![("limit", "100")])
    } else {
        ("/v1/orders", vec![("state", "wait")])
    };
    if let Some(native) = native_opt.as_deref() {
        params.push(("market", native));
    }
    let payload = match client
        .private_get(scope, path, &params, observed_at, deadline)
        .await?
    {
        Ok(val) => val,
        Err(error) => return Ok(crate::adapters::krw_common::KrwObserved::Unknown { error }),
    };
    let Some(rows) = payload.as_array() else {
        return Ok(crate::adapters::krw_common::v1_read::v1_unknown_200(
            crate::adapters::upbit::errors::UPBIT_ERROR_POLICY,
            "orders_not_array",
        ));
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let canonical = row_canonical_symbol(row);
        if parse_canonical_spot_symbol(&canonical).is_err()
            || symbol.is_some_and(|s| !s.eq_ignore_ascii_case(&canonical))
        {
            return Ok(crate::adapters::krw_common::v1_read::v1_unknown_200(
                crate::adapters::upbit::errors::UPBIT_ERROR_POLICY,
                "upbit_list_market_mismatch",
            ));
        }
        match crate::adapters::krw_common::v1_parse::parse_v1_order(
            &canonical,
            row,
            "identifier",
            observed_at,
        ) {
            Ok(order) => out.push(order),
            Err(reason) => {
                return Ok(crate::adapters::krw_common::v1_read::v1_unknown_200(
                    crate::adapters::upbit::errors::UPBIT_ERROR_POLICY,
                    &reason,
                ));
            }
        }
    }
    Ok(crate::adapters::krw_common::KrwObserved::Known(out))
}

pub(crate) async fn fetch_upbit_my_trades<C: qb_types::time::Clock + ?Sized>(
    client: &crate::adapters::upbit::read::UpbitReadClient,
    scope: &crate::adapters::krw_common::KrwScope,
    symbol: Option<&str>,
    since_ms: Option<i64>,
    limit: Option<usize>,
    clock: &C,
    deadline: qb_types::time::Deadline,
) -> Result<
    crate::adapters::krw_common::KrwObserved<Vec<crate::adapters::krw_common::order::KrwMyTrade>>,
    ConnectorError,
> {
    crate::adapters::krw_common::env::validate_krw_read_scope(KrwVenue::Upbit, scope)?;
    let native_opt = opt_native(symbol)?;
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let limit_s = limit.filter(|n| *n != 0).unwrap_or(100).to_string();
    let mut params = vec![("state", "done"), ("limit", limit_s.as_str())];
    if let Some(native) = native_opt.as_deref() {
        params.push(("market", native));
    }
    let payload = match client
        .private_get(scope, "/v1/orders", &params, observed_at, deadline)
        .await?
    {
        Ok(val) => val,
        Err(error) => return Ok(crate::adapters::krw_common::KrwObserved::Unknown { error }),
    };
    let Some(rows) = payload.as_array() else {
        return Ok(crate::adapters::krw_common::v1_read::v1_unknown_200(
            crate::adapters::upbit::errors::UPBIT_ERROR_POLICY,
            "orders_not_array",
        ));
    };
    let mut trades = Vec::new();
    for row in rows {
        let canonical = row_canonical_symbol(row);
        if symbol.is_some_and(|s| !s.eq_ignore_ascii_case(&canonical)) {
            return Ok(crate::adapters::krw_common::v1_read::v1_unknown_200(
                crate::adapters::upbit::errors::UPBIT_ERROR_POLICY,
                "upbit_list_market_mismatch",
            ));
        }
        // Dropping an unreadable order would return a partial trade history as complete.
        let order = match crate::adapters::krw_common::v1_parse::parse_v1_order(
            &canonical,
            row,
            "identifier",
            observed_at,
        ) {
            Ok(order) => order,
            Err(reason) => {
                return Ok(crate::adapters::krw_common::v1_read::v1_unknown_200(
                    crate::adapters::upbit::errors::UPBIT_ERROR_POLICY,
                    &reason,
                ));
            }
        };
        trades.extend(
            order
                .trades
                .into_iter()
                .filter(|tr| since_ms.is_none_or(|min_ts| tr.timestamp_ms >= min_ts)),
        );
    }
    Ok(crate::adapters::krw_common::KrwObserved::Known(trades))
}

/// Additional fields needed by the existing portfolio valuation path. Never invent a cost basis.
#[derive(serde::Serialize)]
pub struct UpbitAccount {
    currency: String,
    balance: String,
    locked: String,
    avg_buy_price: String,
    avg_buy_price_modified: bool,
    unit_currency: String,
}

pub(super) fn account(row: &KrwJson) -> Option<UpbitAccount> {
    let number = |key| {
        row.get(key)?
            .as_decimal()
            .filter(|v| !v.is_sign_negative())
            .map(|d| d.to_string())
    };
    Some(UpbitAccount {
        currency: row.get("currency")?.as_str()?.to_owned(),
        balance: number("balance")?,
        locked: number("locked")?,
        avg_buy_price: number("avg_buy_price")?,
        avg_buy_price_modified: row.get("avg_buy_price_modified")?.as_bool()?,
        unit_currency: row.get("unit_currency")?.as_str()?.to_owned(),
    })
}
