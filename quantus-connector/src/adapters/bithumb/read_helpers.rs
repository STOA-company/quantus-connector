//! Private query helpers for `BithumbReadClient` (keeps `read.rs` compact under 400 lines).
use qb_types::time::{Clock, Deadline};

use crate::{
    adapters::{
        bithumb::read::BithumbReadClient,
        krw_common::{
            errors::{KrwErrorKind, KrwWireError},
            idempotency::{
                is_valid_bithumb_client_order_id, is_valid_exchange_order_id,
                parse_canonical_spot_symbol, parse_krw_v1_native_symbol,
            },
            json::KrwJson,
            order::{KrwMyTrade, KrwOrderLookup},
            v1_parse::parse_v1_order,
            KrwObserved, KrwScope, KrwVenue,
        },
    },
    core::ConnectorError,
};

pub(crate) async fn expand_bithumb_history_trades<C: Clock + ?Sized>(
    client: &BithumbReadClient,
    scope: &KrwScope,
    rows: &[KrwJson],
    capped: usize,
    since_ms: Option<i64>,
    clock: &C,
    deadline: Deadline,
) -> Result<KrwObserved<Vec<KrwMyTrade>>, ConnectorError> {
    let mut trades = Vec::new();
    for row in rows.iter().take(capped) {
        let oid = row
            .get("order_id")
            .or_else(|| row.get("uuid"))
            .and_then(KrwJson::as_scalar_str)
            .unwrap_or("");
        if oid.is_empty() {
            return Ok(bithumb_unknown("history_missing_order_id"));
        }
        let canonical = bithumb_row_canonical_symbol(row);
        let detail_now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let detail = match client
            .private_get(scope, "/v1/order", &[("uuid", oid)], detail_now, deadline)
            .await?
        {
            Ok(val) => val,
            Err(error) => return Ok(KrwObserved::Unknown { error }),
        };
        if !bithumb_lookup_matches(&detail, ("uuid", oid)) {
            return Ok(bithumb_unknown("lookup_mismatch"));
        }
        // Dropping an unreadable order would return a partial trade history as complete.
        let order = match parse_v1_order(&canonical, &detail, "client_order_id", detail_now) {
            Ok(order) => order,
            Err(reason) => return Ok(bithumb_unknown(&reason)),
        };
        trades.extend(
            order
                .trades
                .into_iter()
                .filter(|tr| since_ms.is_none_or(|min_ts| tr.timestamp_ms >= min_ts)),
        );
    }
    Ok(KrwObserved::Known(trades))
}

fn bithumb_unknown<T>(reason: &str) -> KrwObserved<T> {
    crate::adapters::krw_common::v1_read::v1_unknown_200(
        crate::adapters::bithumb::errors::BITHUMB_ERROR_POLICY,
        reason,
    )
}

/// The returned order must be the one asked for. The order id is always echoed; the client id is
/// not documented as echoed, so only a contradicting value is refused.
pub(crate) fn bithumb_lookup_matches(row: &KrwJson, (key, wanted): (&str, &str)) -> bool {
    if key == "uuid" {
        return row
            .get("uuid")
            .or_else(|| row.get("order_id"))
            .and_then(KrwJson::as_scalar_str)
            == Some(wanted);
    }
    row.get("client_order_id")
        .and_then(KrwJson::as_str)
        .is_none_or(|echoed| echoed.is_empty() || echoed == wanted)
}

/// `true` when no market was requested or every row names exactly the requested one.
pub(crate) fn bithumb_rows_match_market(rows: &[KrwJson], native: Option<&str>) -> bool {
    native.is_none_or(|wanted| {
        rows.iter()
            .all(|row| row.get("market").and_then(KrwJson::as_str) == Some(wanted))
    })
}

pub(crate) fn bithumb_opt_native(symbol: Option<&str>) -> Result<Option<String>, ConnectorError> {
    match symbol {
        Some(s) => Ok(Some(
            parse_canonical_spot_symbol(s)
                .map_err(ConnectorError::invalid_config)?
                .to_krw_v1_native(),
        )),
        None => Ok(None),
    }
}

pub(crate) fn bithumb_row_canonical_symbol(row: &KrwJson) -> String {
    let market = row.get("market").and_then(KrwJson::as_str).unwrap_or("");
    parse_krw_v1_native_symbol(market)
        .map(|p| p.canonical)
        .unwrap_or_else(|_| market.to_owned())
}

pub(crate) fn resolve_bithumb_lookup_param(
    lookup: &KrwOrderLookup,
) -> Result<(&'static str, &str), Box<KrwWireError>> {
    let oid = lookup.order_id.as_deref().filter(|s| !s.is_empty());
    let cid = lookup.client_order_id.as_deref().filter(|s| !s.is_empty());
    match (oid, cid) {
        (Some(id), None) if is_valid_exchange_order_id(id) => Ok(("uuid", id)),
        (Some(_), None) => Err(Box::new(bithumb_invalid_order_err(
            "bithumb_invalid_order_id",
            "invalid uuid",
        ))),
        (None, Some(id)) if is_valid_bithumb_client_order_id(id) => Ok(("client_order_id", id)),
        (None, Some(_)) => Err(Box::new(bithumb_invalid_order_err(
            "invalid_bithumb_client_order_id",
            "client_order_id must be 1-36 characters of A-Z a-z 0-9 - _",
        ))),
        (None, None) | (Some(_), Some(_)) => Err(Box::new(bithumb_invalid_order_err(
            "bithumb_lookup_requires_exactly_one_key",
            "Provide exactly one of order_id or client_order_id",
        ))),
    }
}

fn bithumb_invalid_order_err(code: &str, message: &str) -> KrwWireError {
    KrwWireError {
        exchange: KrwVenue::Bithumb,
        status: None,
        kind: KrwErrorKind::InvalidOrder,
        code: Some(code.to_owned()),
        message: message.to_owned(),
        raw_body: None,
        retry_after_secs: None,
        reason: code.to_owned(),
    }
}

pub(crate) async fn fetch_bithumb_open_orders<C: Clock + ?Sized>(
    client: &BithumbReadClient,
    scope: &KrwScope,
    symbol: Option<&str>,
    clock: &C,
    deadline: Deadline,
) -> Result<KrwObserved<Vec<crate::adapters::krw_common::order::KrwOrderSnapshot>>, ConnectorError>
{
    crate::adapters::krw_common::env::validate_krw_read_scope(KrwVenue::Bithumb, scope)?;
    let native_opt = bithumb_opt_native(symbol)?;
    let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
    let mut params = vec![("state", "wait")];
    if let Some(native) = native_opt.as_deref() {
        params.push(("market", native));
    }
    let payload = match client
        .private_get(scope, "/v2/orders/pending", &params, observed_at, deadline)
        .await?
    {
        Ok(val) => val,
        Err(error) => return Ok(KrwObserved::Unknown { error }),
    };
    let Some(rows) = payload.get("data").and_then(KrwJson::as_array) else {
        return Ok(bithumb_unknown("pending_missing_data"));
    };
    if !bithumb_rows_match_market(rows, native_opt.as_deref()) {
        return Ok(bithumb_unknown("pending_market_mismatch"));
    }
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let canonical = bithumb_row_canonical_symbol(row);
        match parse_v1_order(&canonical, row, "client_order_id", observed_at) {
            Ok(order) => out.push(order),
            Err(reason) => {
                return Ok(bithumb_unknown(&reason));
            }
        }
    }
    Ok(KrwObserved::Known(out))
}
