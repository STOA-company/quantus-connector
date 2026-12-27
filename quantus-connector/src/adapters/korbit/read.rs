//! Read-only Korbit v2 spot client with 1+N / 1+k `tickSizePolicy` fetching and 60-second TTL cache.
use std::collections::BTreeSet;

use qb_http_client::header::HeaderMap;
use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed,
};
use rust_decimal::Decimal;

use crate::{
    adapters::{
        korbit::{
            auth::{build_korbit_headers, sign_korbit_params},
            cache::{CatalogueRow, KorbitMarketsCache},
            errors::unwrap_korbit_envelope,
            parse::{
                build_korbit_krw_rules, parse_korbit_market, parse_korbit_orderbook,
                parse_korbit_tick_policy, parse_korbit_ticker,
            },
            read_private::{
                fetch_korbit_balances, fetch_korbit_my_trades, fetch_korbit_open_orders,
                fetch_korbit_order,
            },
            reconcile::reconcile_korbit_order,
            KorbitConfig,
        },
        krw_common::{
            auth::{unix_millis, url_encode_params, validate_credentials, KrwCredentials},
            env::validate_krw_read_scope,
            errors::KrwWireError,
            http::{format_target, KrwHttpTransport},
            idempotency::parse_canonical_spot_symbol,
            json::KrwJson,
            order::{
                KrwCandleWindow, KrwMyTrade, KrwOrderLookup, KrwOrderSnapshot, KrwReconcileTarget,
                KrwTimeframe,
            },
            tick::{KrwMarket, KrwTickLadder, TickLadderError},
            KrwBalanceSnapshot, KrwCandle, KrwObserved, KrwOrderBook, KrwPublicTrade, KrwQuote,
            KrwScope, KrwVenue,
        },
    },
    core::ConnectorError,
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
};

const SAMPLE_PATH: &str = "/v2/currencyPairs";

/// Read-only Korbit v2 spot REST client. Defaults strictly to loopback/mock origins.
pub struct KorbitReadClient {
    transport: KrwHttpTransport,
    credentials: KrwCredentials,
    cache: KorbitMarketsCache,
}

impl KorbitReadClient {
    pub fn new(config: KorbitConfig) -> Result<Self, ConnectorError> {
        validate_credentials("korbit", &config.credentials)?;
        if config.markets_ttl_secs <= 0 {
            return Err(ConnectorError::invalid_config("invalid_korbit_markets_ttl"));
        }
        let transport = KrwHttpTransport::new_read_only(
            KrwVenue::Korbit,
            &config.base_url,
            SAMPLE_PATH,
            config.allow_approved_external_read_hosts,
        )?;
        Ok(Self {
            transport,
            credentials: config.credentials,
            cache: KorbitMarketsCache::new(config.markets_ttl_secs),
        })
    }

    /// Clears the in-memory 60-second market catalogue and tick-policy cache.
    pub fn invalidate_markets_cache(&self) {
        self.cache.clear();
    }

    /// Fetches Korbit currency pairs plus `GET /v2/tickSizePolicy?symbol=` for active KRW pairs
    /// (`1+N` when `symbols` is `None`, `1+k` when `symbols` is `Some`), cached for `markets_ttl_secs`
    /// (default 60s). Empty results and failed policy calls are never cached.
    pub async fn fetch_markets<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        symbols: Option<&[&str]>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<Vec<KrwMarket>>, ConnectorError> {
        validate_krw_read_scope(KrwVenue::Korbit, scope)?;
        let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let catalogue = match self.load_or_fetch_catalogue(scope, now, deadline).await? {
            Ok(rows) => rows,
            Err(error) => return Ok(KrwObserved::Unknown { error }),
        };
        let selected = select_catalogue_rows(catalogue, symbols);
        let mut out = Vec::with_capacity(selected.len());
        for mut row in selected {
            if row.market.quote == "KRW" && row.market.active {
                let policy = self
                    .load_or_fetch_policy(scope, &row.market.native, now, deadline)
                    .await?;
                row.market.public_rules = Some(build_korbit_krw_rules(
                    row.market.min_notional,
                    row.max_notional,
                    policy,
                ));
            }
            out.push(row.market);
        }
        Ok(KrwObserved::Known(out))
    }

    /// Resolves the price tick for `symbol` at `price` through the 60-second TTL cache.
    pub async fn tick_at<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        symbol: &str,
        price: Decimal,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Option<Decimal>, ConnectorError> {
        let canonical = parse_canonical_spot_symbol(symbol)
            .map_err(ConnectorError::invalid_config)?
            .canonical;
        match self
            .fetch_markets(scope, Some(&[canonical.as_str()]), clock, deadline)
            .await?
        {
            KrwObserved::Known(list) => Ok(list.first().and_then(|m| m.tick_at(price))),
            KrwObserved::Unknown { .. } => Ok(None),
        }
    }

    pub async fn fetch_ticker<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        symbol: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<KrwQuote>, ConnectorError> {
        validate_krw_read_scope(KrwVenue::Korbit, scope)?;
        let sym = parse_canonical_spot_symbol(symbol).map_err(ConnectorError::invalid_config)?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let native = sym.to_korbit_native();
        let target = format_target("/v2/tickers", &url_encode_params(&[("symbol", &native)]));
        let data = match self.public_get(scope, &target, deadline).await? {
            Ok(val) => val,
            Err(error) => return Ok(KrwObserved::Unknown { error }),
        };
        let Some(first) = data.as_array().and_then(|arr| arr.first()) else {
            return Ok(korbit_unknown_200("korbit_empty_ticker"));
        };
        match parse_korbit_ticker(&sym.canonical, &sym.quote, first, observed_at) {
            Ok(q) => Ok(KrwObserved::Known(q)),
            Err(reason) => Ok(korbit_unknown_200(&format!("korbit_{reason}"))),
        }
    }

    /// `GET /v2/orderbook?symbol={native}` (sends NO `limit` parameter per Korbit docs).
    pub async fn fetch_order_book<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        symbol: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<KrwOrderBook>, ConnectorError> {
        validate_krw_read_scope(KrwVenue::Korbit, scope)?;
        let sym = parse_canonical_spot_symbol(symbol).map_err(ConnectorError::invalid_config)?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let native = sym.to_korbit_native();
        let target = format_target("/v2/orderbook", &url_encode_params(&[("symbol", &native)]));
        let data = match self.public_get(scope, &target, deadline).await? {
            Ok(val) => val,
            Err(error) => return Ok(KrwObserved::Unknown { error }),
        };
        match parse_korbit_orderbook(&sym.canonical, &data, observed_at) {
            Ok(book) => Ok(KrwObserved::Known(book)),
            Err(reason) => Ok(korbit_unknown_200(&format!("korbit_{reason}"))),
        }
    }

    pub async fn fetch_candles<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        symbol: &str,
        timeframe: KrwTimeframe,
        window: KrwCandleWindow,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<Vec<KrwCandle>>, ConnectorError> {
        crate::adapters::korbit::read_private::fetch_korbit_candles(
            self, scope, symbol, timeframe, window, clock, deadline,
        )
        .await
    }

    pub async fn fetch_public_trades<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        symbol: &str,
        limit: usize,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<Vec<KrwPublicTrade>>, ConnectorError> {
        crate::adapters::korbit::read_private::fetch_korbit_public_trades(
            self, scope, symbol, limit, clock, deadline,
        )
        .await
    }

    pub async fn fetch_balances<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<KrwBalanceSnapshot>, ConnectorError> {
        fetch_korbit_balances(self, scope, clock, deadline).await
    }

    pub async fn fetch_order<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        lookup: &KrwOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<KrwOrderSnapshot>, ConnectorError> {
        fetch_korbit_order(self, scope, lookup, clock, deadline).await
    }

    pub async fn fetch_open_orders<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<Vec<KrwOrderSnapshot>>, ConnectorError> {
        fetch_korbit_open_orders(self, scope, symbol, clock, deadline).await
    }

    pub async fn fetch_my_trades<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        symbol: Option<&str>,
        since_ms: Option<i64>,
        limit: Option<usize>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<Vec<KrwMyTrade>>, ConnectorError> {
        fetch_korbit_my_trades(self, scope, symbol, since_ms, limit, clock, deadline).await
    }

    pub async fn reconcile_order<L, C>(
        &self,
        scope: &KrwScope,
        target: &KrwReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        reconcile_korbit_order(self, scope, target, ledger, clock, deadline).await
    }

    async fn load_or_fetch_catalogue(
        &self,
        scope: &KrwScope,
        now: UtcInstant,
        deadline: Deadline,
    ) -> Result<Result<Vec<CatalogueRow>, KrwWireError>, ConnectorError> {
        if let Some(cached) = self.cache.get_catalogue(now) {
            return Ok(Ok(cached));
        }
        let data = match self
            .public_get(scope, "/v2/currencyPairs", deadline)
            .await?
        {
            Ok(val) => val,
            Err(error) => return Ok(Err(error)),
        };
        let Some(items) = data.as_array() else {
            return Ok(Err(KrwWireError::unknown(
                KrwVenue::Korbit,
                Some(200),
                "korbit_markets_not_array".to_owned(),
            )));
        };
        let mut rows = Vec::with_capacity(items.len());
        for item in items {
            let (market, max_notional) = match parse_korbit_market(item) {
                Ok(pair) => pair,
                Err(reason) => {
                    return Ok(Err(KrwWireError::unknown(
                        KrwVenue::Korbit,
                        Some(200),
                        format!("korbit_{reason}"),
                    )))
                }
            };
            rows.push(CatalogueRow {
                market,
                max_notional,
            });
        }
        self.cache.put_catalogue(now, &rows);
        Ok(Ok(rows))
    }

    async fn load_or_fetch_policy(
        &self,
        scope: &KrwScope,
        native: &str,
        now: UtcInstant,
        deadline: Deadline,
    ) -> Result<Result<KrwTickLadder, TickLadderError>, ConnectorError> {
        if let Some(cached) = self.cache.get_policy(native, now) {
            return Ok(Ok(cached));
        }
        let target = format_target(
            "/v2/tickSizePolicy",
            &url_encode_params(&[("symbol", native)]),
        );
        let data = match self.public_get(scope, &target, deadline).await? {
            Ok(val) => val,
            Err(_) => return Ok(Err(TickLadderError::RequestFailed)),
        };
        match parse_korbit_tick_policy(native, &data) {
            Ok(ladder) => {
                self.cache
                    .put_policy(native.to_owned(), now, ladder.clone());
                Ok(Ok(ladder))
            }
            Err(err) => Ok(Err(err)),
        }
    }

    pub(crate) async fn public_get(
        &self,
        scope: &KrwScope,
        target: &str,
        deadline: Deadline,
    ) -> Result<Result<KrwJson, KrwWireError>, ConnectorError> {
        match self
            .transport
            .send_read(scope.mode, target, HeaderMap::new(), deadline)
            .await?
        {
            Ok(resp) => Ok(
                unwrap_korbit_envelope(resp.status, &resp.headers, &resp.body, false)
                    .map_err(|e| *e),
            ),
            Err(err) => Ok(Err(err)),
        }
    }

    pub(crate) async fn private_get(
        &self,
        scope: &KrwScope,
        path: &str,
        params: &[(&str, &str)],
        observed_at: UtcInstant,
        deadline: Deadline,
    ) -> Result<Result<KrwJson, KrwWireError>, ConnectorError> {
        let ts_ms = unix_millis(observed_at)?;
        let query = sign_korbit_params(self.credentials.api_secret.expose(), params, ts_ms)?;
        let headers = build_korbit_headers(&self.credentials, false)?;
        let target = format_target(path, &query);
        match self
            .transport
            .send_read(scope.mode, &target, headers, deadline)
            .await?
        {
            Ok(resp) => Ok(
                unwrap_korbit_envelope(resp.status, &resp.headers, &resp.body, false)
                    .map_err(|e| *e),
            ),
            Err(err) => Ok(Err(err)),
        }
    }
}

fn select_catalogue_rows(rows: Vec<CatalogueRow>, symbols: Option<&[&str]>) -> Vec<CatalogueRow> {
    let Some(wanted) = symbols else {
        return rows;
    };
    let set: BTreeSet<&str> = wanted.iter().copied().collect();
    rows.into_iter()
        .filter(|r| set.contains(r.market.symbol.as_str()))
        .collect()
}

pub(crate) fn korbit_unknown_200<T>(reason: &str) -> KrwObserved<T> {
    KrwObserved::Unknown {
        error: KrwWireError::unknown(KrwVenue::Korbit, Some(200), reason.to_owned()),
    }
}
