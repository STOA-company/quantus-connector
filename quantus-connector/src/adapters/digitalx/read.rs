//! Read-only DigitalX Open API v2 quotation and private account client.
use std::fmt;

use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use rust_decimal::Decimal;

use crate::{
    adapters::digitalx::{
        http::DigitalXTransport,
        parse::{parse_balances, parse_my_trades, parse_order_obj},
        parse_market::{
            parse_candles, parse_currency_pairs, parse_order_book, parse_public_trades,
            parse_tick_size_policy, parse_ticker,
        },
        types::{
            digitalx_is_valid_client_order_id, digitalx_to_native_symbol, DigitalXBalanceEntry,
            DigitalXCandle, DigitalXCandleInterval, DigitalXConfig, DigitalXMarketPair,
            DigitalXMyTrade, DigitalXOrderBook, DigitalXOrderLookup, DigitalXOrderSnapshot,
            DigitalXPublicTrade, DigitalXTickTier, DigitalXTicker,
        },
    },
    core::{is_safe_identifier, ConnectorError, Mode},
};

const OPEN_ORDERS_LIMIT: &str = "1000";
const DEFAULT_MY_TRADES_LIMIT: u32 = 500;

/// Read-only client for DigitalX Open API v2 (public quotation + signed private reads).
pub struct DigitalXReadClient {
    transport: DigitalXTransport,
}

impl fmt::Debug for DigitalXReadClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DigitalXReadClient")
            .field("origin", &self.transport.origin)
            .finish()
    }
}

impl DigitalXReadClient {
    pub fn new(config: DigitalXConfig) -> Result<Self, ConnectorError> {
        Ok(Self {
            transport: DigitalXTransport::new_for_read_only(config)?,
        })
    }

    pub async fn currency_pairs(
        &self,
        mode: Mode,
        deadline: Deadline,
    ) -> Result<Observed<Vec<DigitalXMarketPair>>, ConnectorError> {
        match self
            .transport
            .public_get(mode, "/v2/currencyPairs", &[], deadline)
            .await?
        {
            Ok(data) => Ok(into_observed(parse_currency_pairs(&data))),
            Err(err) => Ok(Observed::Unknown { reason: err.reason }),
        }
    }

    pub async fn tick_size_policy(
        &self,
        mode: Mode,
        symbol: &str,
        deadline: Deadline,
    ) -> Result<Observed<Vec<DigitalXTickTier>>, ConnectorError> {
        let native = digitalx_to_native_symbol(symbol)?;
        match self
            .transport
            .public_get(mode, "/v2/tickSizePolicy", &[("symbol", &native)], deadline)
            .await?
        {
            Ok(data) => Ok(into_observed(parse_tick_size_policy(&native, &data))),
            Err(err) => Ok(Observed::Unknown { reason: err.reason }),
        }
    }

    pub async fn ticker(
        &self,
        mode: Mode,
        symbol: &str,
        deadline: Deadline,
    ) -> Result<Observed<DigitalXTicker>, ConnectorError> {
        let native = digitalx_to_native_symbol(symbol)?;
        match self
            .transport
            .public_get(mode, "/v2/tickers", &[("symbol", &native)], deadline)
            .await?
        {
            Ok(data) => Ok(into_observed(parse_ticker(symbol, &data))),
            Err(err) => Ok(Observed::Unknown { reason: err.reason }),
        }
    }

    pub async fn order_book(
        &self,
        mode: Mode,
        symbol: &str,
        deadline: Deadline,
    ) -> Result<Observed<DigitalXOrderBook>, ConnectorError> {
        let native = digitalx_to_native_symbol(symbol)?;
        match self
            .transport
            .public_get(mode, "/v2/orderbook", &[("symbol", &native)], deadline)
            .await?
        {
            Ok(data) => Ok(into_observed(parse_order_book(symbol, &data))),
            Err(err) => Ok(Observed::Unknown { reason: err.reason }),
        }
    }

    pub async fn public_trades(
        &self,
        mode: Mode,
        symbol: &str,
        limit: u32,
        deadline: Deadline,
    ) -> Result<Observed<Vec<DigitalXPublicTrade>>, ConnectorError> {
        if limit == 0 {
            return Err(ConnectorError::invalid_config("digitalx_invalid_limit"));
        }
        let native = digitalx_to_native_symbol(symbol)?;
        let lim = limit.to_string();
        match self
            .transport
            .public_get(
                mode,
                "/v2/trades",
                &[("symbol", &native), ("limit", &lim)],
                deadline,
            )
            .await?
        {
            Ok(data) => Ok(into_observed(parse_public_trades(symbol, &data))),
            Err(err) => Ok(Observed::Unknown { reason: err.reason }),
        }
    }

    pub async fn candles(
        &self,
        mode: Mode,
        symbol: &str,
        interval: DigitalXCandleInterval,
        limit: u32,
        range_ms: (Option<i64>, Option<i64>),
        deadline: Deadline,
    ) -> Result<Observed<Vec<DigitalXCandle>>, ConnectorError> {
        let (start_ms, end_ms) = range_ms;
        if limit == 0 {
            return Err(ConnectorError::invalid_config("digitalx_invalid_limit"));
        }
        let native = digitalx_to_native_symbol(symbol)?;
        let lim = limit.to_string();
        let start_s = start_ms.map(|v| v.to_string());
        let end_s = end_ms.map(|v| v.to_string());
        let mut params = vec![
            ("symbol", native.as_str()),
            ("interval", interval.as_wire_str()),
            ("limit", lim.as_str()),
        ];
        if let Some(ref s) = start_s {
            params.push(("start", s.as_str()));
        }
        if let Some(ref e) = end_s {
            params.push(("end", e.as_str()));
        }
        match self
            .transport
            .public_get(mode, "/v2/candles", &params, deadline)
            .await?
        {
            Ok(data) => Ok(into_observed(parse_candles(&data))),
            Err(err) => Ok(Observed::Unknown { reason: err.reason }),
        }
    }

    pub async fn balances<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<DigitalXBalanceEntry>>, ConnectorError> {
        match self
            .transport
            .signed_get(mode, "/v2/balance", &[], clock, deadline)
            .await?
        {
            Ok((data, _)) => Ok(into_observed(parse_balances(&data))),
            Err(err) => Ok(Observed::Unknown { reason: err.reason }),
        }
    }

    pub async fn available_balance_exact<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        asset: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Decimal>, ConnectorError> {
        let wanted = asset.to_ascii_uppercase();
        match self.balances(mode, clock, deadline).await? {
            Observed::Known(rows) => {
                let free = rows
                    .into_iter()
                    .find(|row| row.asset == wanted)
                    .map_or(Decimal::ZERO, |row| row.available);
                Ok(Observed::Known(free))
            }
            Observed::Unknown { reason } => Ok(Observed::Unknown { reason }),
        }
    }

    pub async fn order<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        symbol: &str,
        lookup: &DigitalXOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<DigitalXOrderSnapshot>, ConnectorError> {
        fetch_digitalx_order(&self.transport, mode, symbol, lookup, clock, deadline).await
    }

    pub async fn open_orders<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        symbol: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<DigitalXOrderSnapshot>>, ConnectorError> {
        let native = digitalx_to_native_symbol(symbol)?;
        match self
            .transport
            .signed_get(
                mode,
                "/v2/openOrders",
                &[("symbol", &native), ("limit", OPEN_ORDERS_LIMIT)],
                clock,
                deadline,
            )
            .await?
        {
            Ok((data, _)) => {
                let parsed = data
                    .as_array()
                    .ok_or_else(|| "digitalx_open_orders_not_array".to_owned())
                    .and_then(|arr| {
                        arr.iter()
                            .map(|item| {
                                let obj = item
                                    .as_object()
                                    .ok_or_else(|| "digitalx_order_row_not_object".to_owned())?;
                                parse_order_obj(symbol, obj)
                            })
                            .collect::<Result<Vec<_>, _>>()
                    });
                Ok(into_observed(parsed))
            }
            Err(err) => Ok(Observed::Unknown { reason: err.reason }),
        }
    }

    pub async fn my_trades<C: Clock + ?Sized>(
        &self,
        mode: Mode,
        symbol: &str,
        since_ms: Option<i64>,
        limit: Option<u32>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<DigitalXMyTrade>>, ConnectorError> {
        fetch_digitalx_my_trades(
            &self.transport,
            mode,
            symbol,
            since_ms,
            limit,
            clock,
            deadline,
        )
        .await
    }
}

pub(crate) async fn fetch_digitalx_order<C: Clock + ?Sized>(
    transport: &DigitalXTransport,
    mode: Mode,
    symbol: &str,
    lookup: &DigitalXOrderLookup,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<DigitalXOrderSnapshot>, ConnectorError> {
    let native = digitalx_to_native_symbol(symbol)?;
    let (key_name, key_val) = match lookup {
        DigitalXOrderLookup::OrderId(id) => {
            if !is_safe_identifier(id) {
                return Err(ConnectorError::invalid_config("digitalx_invalid_order_id"));
            }
            ("orderId", id.as_str())
        }
        DigitalXOrderLookup::ClientOrderId(cid) => {
            if !digitalx_is_valid_client_order_id(cid) {
                return Err(ConnectorError::invalid_config(
                    "digitalx_invalid_client_order_id",
                ));
            }
            ("clientOrderId", cid.as_str())
        }
    };
    match transport
        .signed_get(
            mode,
            "/v2/orders",
            &[("symbol", &native), (key_name, key_val)],
            clock,
            deadline,
        )
        .await?
    {
        Ok((data, _)) => {
            let parsed = data
                .as_object()
                .ok_or_else(|| "digitalx_malformed_order_response".to_owned())
                .and_then(|obj| parse_order_obj(symbol, obj))
                .and_then(|snap| verify_lookup(snap, lookup));
            Ok(into_observed(parsed))
        }
        Err(err) => Ok(Observed::Unknown { reason: err.reason }),
    }
}

/// The returned order must be the one asked for; an omitted client id is tolerated, a wrong one not.
fn verify_lookup(
    snap: DigitalXOrderSnapshot,
    lookup: &DigitalXOrderLookup,
) -> Result<DigitalXOrderSnapshot, String> {
    let matches = match lookup {
        DigitalXOrderLookup::OrderId(id) => snap.order_id == *id,
        DigitalXOrderLookup::ClientOrderId(cid) => snap
            .client_order_id
            .as_ref()
            .is_none_or(|echoed| echoed == cid),
    };
    if matches {
        Ok(snap)
    } else {
        Err("digitalx_order_lookup_mismatch".to_owned())
    }
}

pub(crate) async fn fetch_digitalx_my_trades<C: Clock + ?Sized>(
    transport: &DigitalXTransport,
    mode: Mode,
    symbol: &str,
    since_ms: Option<i64>,
    limit: Option<u32>,
    clock: &C,
    deadline: Deadline,
) -> Result<Observed<Vec<DigitalXMyTrade>>, ConnectorError> {
    let native = digitalx_to_native_symbol(symbol)?;
    let lim_val = limit.unwrap_or(DEFAULT_MY_TRADES_LIMIT);
    if lim_val == 0 {
        return Err(ConnectorError::invalid_config("digitalx_invalid_limit"));
    }
    let lim = lim_val.to_string();
    let since_s = since_ms.map(|v| v.to_string());
    let mut params = vec![("symbol", native.as_str()), ("limit", lim.as_str())];
    if let Some(ref s) = since_s {
        params.push(("startTime", s.as_str()));
    }
    match transport
        .signed_get(mode, "/v2/myTrades", &params, clock, deadline)
        .await?
    {
        Ok((data, _)) => Ok(into_observed(parse_my_trades(symbol, &data))),
        Err(err) => Ok(Observed::Unknown { reason: err.reason }),
    }
}

fn into_observed<T>(res: Result<T, String>) -> Observed<T> {
    match res {
        Ok(value) => Observed::Known(value),
        Err(reason) => Observed::Unknown { reason },
    }
}
