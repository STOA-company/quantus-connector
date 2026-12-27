//! Read-only Bithumb spot client (v1 public + v1/v2 mixed private, naive-KST candle `to`,
//! bounded `1+N` `fetch_my_trades` fan-out capped at 50).
use std::sync::{atomic::AtomicU64, Mutex};

use qb_types::{
    time::{Clock, Deadline, UtcInstant},
    Observed,
};
use rust_decimal::Decimal;

use crate::{
    adapters::{
        bithumb::{
            auth::build_bithumb_auth_headers,
            bithumb_krw_public_rules,
            errors::{unwrap_bithumb_response, BITHUMB_ERROR_POLICY},
            read_helpers::{
                bithumb_lookup_matches, bithumb_opt_native, bithumb_rows_match_market,
                expand_bithumb_history_trades, resolve_bithumb_lookup_param,
            },
            reconcile::reconcile_bithumb_order,
            BithumbConfig,
        },
        krw_common::{
            auth::{
                format_naive_kst_from_ms, next_nonce, unix_millis, url_encode_params,
                validate_credentials, JwtAlg, KrwCredentials,
            },
            env::validate_krw_read_scope,
            errors::KrwWireError,
            http::{format_target, KrwHttpTransport},
            idempotency::parse_canonical_spot_symbol,
            json::KrwJson,
            order::{
                KrwCandleWindow, KrwMyTrade, KrwOrderLookup, KrwOrderSnapshot, KrwReconcileTarget,
                KrwTimeframe,
            },
            tick::KrwMarket,
            v1_parse::{parse_v1_balances, parse_v1_market, parse_v1_order},
            v1_read::{
                fetch_v1_candles, fetch_v1_order_book, fetch_v1_public_trades, fetch_v1_ticker,
                filter_markets, v1_public_get, v1_unknown_200, V1CandleQuery,
            },
            KrwBalanceSnapshot, KrwCandle, KrwObserved, KrwOrderBook, KrwPublicTrade, KrwQuote,
            KrwScope, KrwVenue,
        },
    },
    core::ConnectorError,
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
};

const SAMPLE_PATH: &str = "/v1/market/all";
const MY_TRADES_DEFAULT_LIMIT: usize = 20;
const MY_TRADES_MAX_LIMIT: usize = 50;

struct CachedBithumbMarkets {
    fetched_at: UtcInstant,
    markets: Vec<KrwMarket>,
}

/// Read-only Bithumb spot REST client. Defaults strictly to loopback/mock origins.
pub struct BithumbReadClient {
    transport: KrwHttpTransport,
    credentials: KrwCredentials,
    jwt_alg: JwtAlg,
    nonce_seq: AtomicU64,
    markets_ttl_secs: i64,
    markets_cache: Mutex<Option<CachedBithumbMarkets>>,
}

impl BithumbReadClient {
    pub fn new(config: BithumbConfig) -> Result<Self, ConnectorError> {
        validate_credentials("bithumb", &config.credentials)?;
        if config.markets_ttl_secs <= 0 {
            return Err(ConnectorError::invalid_config(
                "invalid_bithumb_markets_ttl",
            ));
        }
        let transport = KrwHttpTransport::new_read_only(
            KrwVenue::Bithumb,
            &config.base_url,
            SAMPLE_PATH,
            config.allow_approved_external_read_hosts,
        )?;
        Ok(Self {
            transport,
            credentials: config.credentials,
            jwt_alg: config.jwt_alg,
            nonce_seq: AtomicU64::new(1),
            markets_ttl_secs: config.markets_ttl_secs,
            markets_cache: Mutex::new(None),
        })
    }

    pub async fn fetch_markets<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        symbols: Option<&[&str]>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<Vec<KrwMarket>>, ConnectorError> {
        validate_krw_read_scope(KrwVenue::Bithumb, scope)?;
        let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        if let Some(cached) = self.read_cached_markets(now) {
            return Ok(KrwObserved::Known(filter_markets(cached, symbols)));
        }
        let target = format_target(
            "/v1/market/all",
            &url_encode_params(&[("is_details", "true")]),
        );
        let payload = match v1_public_get(
            &self.transport,
            BITHUMB_ERROR_POLICY,
            scope,
            &target,
            deadline,
        )
        .await?
        {
            Ok(val) => val,
            Err(error) => return Ok(KrwObserved::Unknown { error }),
        };
        let Some(rows) = payload.as_array() else {
            return Ok(v1_unknown_200(BITHUMB_ERROR_POLICY, "markets_not_array"));
        };
        let mut markets = Vec::with_capacity(rows.len());
        for row in rows {
            let mut m = match parse_v1_market(KrwVenue::Bithumb, row) {
                Ok(parsed) => parsed,
                Err(reason) => return Ok(v1_unknown_200(BITHUMB_ERROR_POLICY, &reason)),
            };
            if m.quote == "KRW" {
                m.min_notional = Some(Decimal::new(5000, 0));
                m.amount_step = Some(Decimal::new(1, 8));
                m.public_rules = bithumb_krw_public_rules();
            }
            markets.push(m);
        }
        if !markets.is_empty() {
            self.write_cached_markets(now, &markets);
        }
        Ok(KrwObserved::Known(filter_markets(markets, symbols)))
    }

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
        fetch_v1_ticker(
            &self.transport,
            BITHUMB_ERROR_POLICY,
            scope,
            symbol,
            clock,
            deadline,
        )
        .await
    }

    pub async fn fetch_order_book<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        symbol: &str,
        limit: usize,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<KrwOrderBook>, ConnectorError> {
        fetch_v1_order_book(
            &self.transport,
            BITHUMB_ERROR_POLICY,
            scope,
            symbol,
            limit,
            clock,
            deadline,
        )
        .await
    }

    /// Formats `to` as **naive KST** (`YYYY-MM-DDTHH:MM:SS`, no timezone suffix!).
    pub async fn fetch_candles<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        symbol: &str,
        timeframe: KrwTimeframe,
        window: KrwCandleWindow,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<Vec<KrwCandle>>, ConnectorError> {
        let query = V1CandleQuery {
            symbol,
            timeframe,
            since_ms: window.since_ms,
            until_ms: window.until_ms,
            limit: window.limit,
            format_to: format_naive_kst_from_ms,
        };
        fetch_v1_candles(
            &self.transport,
            BITHUMB_ERROR_POLICY,
            scope,
            query,
            clock,
            deadline,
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
        fetch_v1_public_trades(
            &self.transport,
            BITHUMB_ERROR_POLICY,
            scope,
            symbol,
            limit,
            clock,
            deadline,
        )
        .await
    }

    pub async fn fetch_balances<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<KrwBalanceSnapshot>, ConnectorError> {
        validate_krw_read_scope(KrwVenue::Bithumb, scope)?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let payload = match self
            .private_get(scope, "/v1/accounts", &[], observed_at, deadline)
            .await?
        {
            Ok(val) => val,
            Err(error) => return Ok(KrwObserved::Unknown { error }),
        };
        match parse_v1_balances(KrwVenue::Bithumb, &payload, observed_at) {
            Ok(bal) => Ok(KrwObserved::Known(bal)),
            Err(reason) => Ok(v1_unknown_200(BITHUMB_ERROR_POLICY, &reason)),
        }
    }

    /// `GET /v1/order` enforcing strictly ONE of `uuid` or `client_order_id` (pre-flight).
    pub async fn fetch_order<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        lookup: &KrwOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<KrwOrderSnapshot>, ConnectorError> {
        validate_krw_read_scope(KrwVenue::Bithumb, scope)?;
        let sym =
            parse_canonical_spot_symbol(&lookup.symbol).map_err(ConnectorError::invalid_config)?;
        let param = match resolve_bithumb_lookup_param(lookup) {
            Ok(pair) => pair,
            Err(error) => return Ok(KrwObserved::Unknown { error: *error }),
        };
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let payload = match self
            .private_get(scope, "/v1/order", &[param], observed_at, deadline)
            .await?
        {
            Ok(val) => val,
            Err(error) => return Ok(KrwObserved::Unknown { error }),
        };
        if !bithumb_lookup_matches(&payload, param) {
            return Ok(v1_unknown_200(BITHUMB_ERROR_POLICY, "lookup_mismatch"));
        }
        match parse_v1_order(&sym.canonical, &payload, "client_order_id", observed_at) {
            Ok(order) => Ok(KrwObserved::Known(order)),
            Err(reason) => Ok(v1_unknown_200(BITHUMB_ERROR_POLICY, &reason)),
        }
    }

    /// `GET /v2/orders/pending?state=wait[&market=...]` returning `{"data": [...]}`.
    pub async fn fetch_open_orders<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<Vec<KrwOrderSnapshot>>, ConnectorError> {
        crate::adapters::bithumb::read_helpers::fetch_bithumb_open_orders(
            self, scope, symbol, clock, deadline,
        )
        .await
    }

    /// Flattens fills via `GET /v2/orders/history` + bounded `1+N` `GET /v1/order?uuid=` (cap 50).
    pub async fn fetch_my_trades<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        symbol: Option<&str>,
        since_ms: Option<i64>,
        limit: Option<usize>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<Vec<KrwMyTrade>>, ConnectorError> {
        validate_krw_read_scope(KrwVenue::Bithumb, scope)?;
        let native_opt = bithumb_opt_native(symbol)?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let capped = limit
            .unwrap_or(MY_TRADES_DEFAULT_LIMIT)
            .clamp(1, MY_TRADES_MAX_LIMIT);
        let limit_s = capped.to_string();
        let mut params = vec![("state", "done"), ("limit", limit_s.as_str())];
        if let Some(native) = native_opt.as_deref() {
            params.push(("market", native));
        }
        let history = match self
            .private_get(scope, "/v2/orders/history", &params, observed_at, deadline)
            .await?
        {
            Ok(val) => val,
            Err(error) => return Ok(KrwObserved::Unknown { error }),
        };
        let Some(rows) = history.get("data").and_then(KrwJson::as_array) else {
            return Ok(v1_unknown_200(BITHUMB_ERROR_POLICY, "history_missing_data"));
        };
        if !bithumb_rows_match_market(rows, native_opt.as_deref()) {
            return Ok(v1_unknown_200(
                BITHUMB_ERROR_POLICY,
                "history_market_mismatch",
            ));
        }
        expand_bithumb_history_trades(self, scope, rows, capped, since_ms, clock, deadline).await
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
        reconcile_bithumb_order(self, scope, target, ledger, clock, deadline).await
    }

    pub(crate) async fn private_get(
        &self,
        scope: &KrwScope,
        path: &str,
        params: &[(&str, &str)],
        observed_at: UtcInstant,
        deadline: Deadline,
    ) -> Result<Result<KrwJson, KrwWireError>, ConnectorError> {
        let nonce = next_nonce(&self.nonce_seq, observed_at);
        let ts_ms = unix_millis(observed_at)?;
        let headers = build_bithumb_auth_headers(
            &self.credentials,
            self.jwt_alg,
            &nonce,
            ts_ms,
            params,
            false,
        )?;
        let target = format_target(path, &url_encode_params(params));
        match self
            .transport
            .send_read(scope.mode, &target, headers, deadline)
            .await?
        {
            Ok(resp) => Ok(
                unwrap_bithumb_response(resp.status, &resp.headers, &resp.body, false)
                    .map_err(|e| *e),
            ),
            Err(err) => Ok(Err(err)),
        }
    }

    fn read_cached_markets(&self, now: UtcInstant) -> Option<Vec<KrwMarket>> {
        let guard = self.markets_cache.lock().ok()?;
        let entry = guard.as_ref()?;
        let elapsed = now
            .utc()
            .unix_timestamp()
            .checked_sub(entry.fetched_at.utc().unix_timestamp())?;
        (elapsed >= 0 && elapsed < self.markets_ttl_secs).then(|| entry.markets.clone())
    }

    fn write_cached_markets(&self, now: UtcInstant, markets: &[KrwMarket]) {
        if let Ok(mut guard) = self.markets_cache.lock() {
            *guard = Some(CachedBithumbMarkets {
                fetched_at: now,
                markets: markets.to_vec(),
            });
        }
    }
}
