//! Read-only Upbit spot client with 60-second market rules TTL cache and UTC candle `to`.
mod orders;

use std::sync::{atomic::AtomicU64, Mutex};

use qb_types::time::{Clock, Deadline, UtcInstant};
use rust_decimal::Decimal;

use crate::{
    adapters::{
        krw_common::{
            auth::{
                format_iso_utc_from_ms, next_nonce, url_encode_params, validate_credentials,
                JwtAlg, KrwCredentials,
            },
            env::validate_krw_read_scope,
            errors::KrwWireError,
            http::{format_target, KrwHttpTransport},
            idempotency::parse_canonical_spot_symbol,
            json::KrwJson,
            order::{KrwCandleWindow, KrwTimeframe},
            tick::KrwMarket,
            v1_parse::{parse_v1_balances, parse_v1_market},
            v1_read::{
                fetch_v1_candles, fetch_v1_order_book, fetch_v1_public_trades, fetch_v1_ticker,
                filter_markets, v1_public_get, v1_unknown_200, V1CandleQuery,
            },
            KrwBalanceSnapshot, KrwCandle, KrwObserved, KrwOrderBook, KrwPublicTrade, KrwQuote,
            KrwScope, KrwVenue,
        },
        upbit::{
            auth::build_upbit_auth_headers,
            errors::{unwrap_upbit_response, UPBIT_ERROR_POLICY},
            upbit_krw_public_rules, UpbitConfig,
        },
    },
    core::ConnectorError,
};

const SAMPLE_PATH: &str = "/v1/market/all";

struct CachedUpbitMarkets {
    fetched_at: UtcInstant,
    markets: Vec<KrwMarket>,
}

/// Read-only Upbit spot REST client. Defaults strictly to loopback/mock origins.
pub struct UpbitReadClient {
    transport: KrwHttpTransport,
    credentials: KrwCredentials,
    jwt_alg: JwtAlg,
    nonce_seq: AtomicU64,
    markets_ttl_secs: i64,
    markets_cache: Mutex<Option<CachedUpbitMarkets>>,
}

impl UpbitReadClient {
    pub fn new(config: UpbitConfig) -> Result<Self, ConnectorError> {
        validate_credentials("upbit", &config.credentials)?;
        if config.markets_ttl_secs <= 0 {
            return Err(ConnectorError::invalid_config("invalid_upbit_markets_ttl"));
        }
        let transport = KrwHttpTransport::new_read_only(
            KrwVenue::Upbit,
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
        validate_krw_read_scope(KrwVenue::Upbit, scope)?;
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
            UPBIT_ERROR_POLICY,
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
            return Ok(v1_unknown_200(UPBIT_ERROR_POLICY, "markets_not_array"));
        };
        let mut markets = Vec::with_capacity(rows.len());
        for row in rows {
            let mut m = match parse_v1_market(KrwVenue::Upbit, row) {
                Ok(parsed) => parsed,
                Err(reason) => return Ok(v1_unknown_200(UPBIT_ERROR_POLICY, &reason)),
            };
            if m.quote == "KRW" {
                m.min_notional = Some(Decimal::new(5000, 0));
                m.public_rules = upbit_krw_public_rules();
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
            UPBIT_ERROR_POLICY,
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
            UPBIT_ERROR_POLICY,
            scope,
            symbol,
            limit,
            clock,
            deadline,
        )
        .await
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
        let query = V1CandleQuery {
            symbol,
            timeframe,
            since_ms: window.since_ms,
            until_ms: window.until_ms,
            limit: window.limit,
            format_to: format_iso_utc_from_ms,
        };
        fetch_v1_candles(
            &self.transport,
            UPBIT_ERROR_POLICY,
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
            UPBIT_ERROR_POLICY,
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
        validate_krw_read_scope(KrwVenue::Upbit, scope)?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let payload = match self
            .private_get(scope, "/v1/accounts", &[], observed_at, deadline)
            .await?
        {
            Ok(val) => val,
            Err(error) => return Ok(KrwObserved::Unknown { error }),
        };
        match parse_v1_balances(KrwVenue::Upbit, &payload, observed_at) {
            Ok(bal) => Ok(KrwObserved::Known(bal)),
            Err(reason) => Ok(v1_unknown_200(UPBIT_ERROR_POLICY, &reason)),
        }
    }

    pub async fn fetch_account_details<C: Clock + ?Sized>(
        &self,
        scope: &KrwScope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<KrwObserved<Vec<super::read_helpers::UpbitAccount>>, ConnectorError> {
        validate_krw_read_scope(KrwVenue::Upbit, scope)?;
        let now = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        let payload = match self
            .private_get(scope, "/v1/accounts", &[], now, deadline)
            .await?
        {
            Ok(val) => val,
            Err(error) => return Ok(KrwObserved::Unknown { error }),
        };
        Ok(
            match payload.as_array().and_then(|rows| {
                rows.iter()
                    .map(super::read_helpers::account)
                    .collect::<Option<Vec<_>>>()
            }) {
                Some(rows) => KrwObserved::Known(rows),
                None => v1_unknown_200(UPBIT_ERROR_POLICY, "upbit_invalid_account_details"),
            },
        )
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
        let headers =
            build_upbit_auth_headers(&self.credentials, self.jwt_alg, &nonce, params, false)?;
        let target = format_target(path, &url_encode_params(params));
        match self
            .transport
            .send_read(scope.mode, &target, headers, deadline)
            .await?
        {
            Ok(resp) => Ok(
                unwrap_upbit_response(resp.status, &resp.headers, &resp.body, false)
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
            *guard = Some(CachedUpbitMarkets {
                fetched_at: now,
                markets: markets.to_vec(),
            });
        }
    }
}
