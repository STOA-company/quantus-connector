//! Private Binance Spot/USDT-Linear adapter module (read-only, reconcile, and guarded writes).
pub(crate) mod auth;
pub(crate) mod env;
pub(crate) mod errors;
pub(crate) mod http;
pub(crate) mod json;
pub(crate) mod order;
pub(crate) mod order_client;
pub(crate) mod order_client_algo;
pub(crate) mod order_dispatch;
pub(crate) mod order_fingerprint;
pub(crate) mod order_gate;
pub(crate) mod order_ledger;
pub(crate) mod order_ledger_algo;
pub(crate) mod order_ledger_finish;
pub(crate) mod order_outcomes;
pub(crate) mod order_reply;
pub(crate) mod order_validate;
pub(crate) mod order_validate_exit;
pub(crate) mod order_wire;
pub(crate) mod read;
pub(crate) mod read_order_parse;
pub(crate) mod read_orders;
pub(crate) mod read_parse;
pub(crate) mod read_parse_helpers;
pub(crate) mod read_position_parse;
pub(crate) mod read_rules_parse;
pub(crate) mod read_trade_parse;
pub(crate) mod read_types;
pub(crate) mod reconcile;
pub(crate) mod reconcile_eval;
pub(crate) mod types;

use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::binance::{
        auth::BinanceCredentials,
        env::{
            require_mock_env, require_read_origins, BinanceEnv, DEFAULT_BINANCE_MAX_PAGES,
            DEFAULT_BINANCE_RECV_WINDOW_MS,
        },
        http::BinanceTransport,
        read::{
            fetch_binance_balances, fetch_binance_exchange_rules, fetch_binance_funding_rate,
            fetch_binance_order_book, fetch_binance_positions, fetch_binance_quote,
        },
        read_orders::{
            fetch_binance_my_trades, fetch_binance_open_algo_orders, fetch_binance_open_orders,
            fetch_binance_order_status,
        },
        read_types::{
            BinanceAlgoOrderSnapshot, BinanceMyTradesQuery, BinanceOrderLookup,
            BinanceOrderStatusSnapshot, BinanceReconcileTarget, BinanceTradeFill,
        },
        reconcile::reconcile_binance_order,
        types::{
            BinanceExchangeRule, BinanceFundingRate, BinanceOrderBookSnapshot,
            BinancePositionSnapshot,
        },
    },
    core::{BalanceSnapshot, ConnectorError, Instrument, Quote, Scope},
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
};

/// Configuration for the Binance Spot/USDT-Linear adapter and guarded order client.
#[derive(Debug)]
pub struct BinanceConfig {
    pub spot_base_url: Option<String>,
    pub linear_base_url: Option<String>,
    pub credentials: BinanceCredentials,
    pub env: BinanceEnv,
    pub dry_run: bool,
    pub recv_window_ms: u64,
    pub max_pages: usize,
    pub allow_approved_external_read_hosts: bool,
}

impl BinanceConfig {
    /// Creates a safe-by-default Binance config (`Mock`, `dry_run = true`, `recv_window_ms = 5000`, `max_pages = 20`).
    pub fn new(credentials: BinanceCredentials) -> Self {
        Self {
            spot_base_url: None,
            linear_base_url: None,
            credentials,
            env: BinanceEnv::Mock,
            dry_run: true,
            recv_window_ms: DEFAULT_BINANCE_RECV_WINDOW_MS,
            max_pages: DEFAULT_BINANCE_MAX_PAGES,
            allow_approved_external_read_hosts: false,
        }
    }

    pub fn with_spot_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.spot_base_url = Some(base_url.into());
        self
    }

    pub fn with_linear_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.linear_base_url = Some(base_url.into());
        self
    }

    pub fn with_env(mut self, env: BinanceEnv) -> Self {
        self.env = env;
        self
    }

    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    pub fn with_recv_window_ms(mut self, recv_window_ms: u64) -> Self {
        self.recv_window_ms = recv_window_ms;
        self
    }

    pub fn with_max_pages(mut self, max_pages: usize) -> Self {
        self.max_pages = max_pages;
        self
    }

    /// Opts a read-only (`Broker<ReadOnly>`) adapter into pinned official Binance HTTPS hosts.
    ///
    /// Ignored by [`crate::BinanceOrderClient`], which unconditionally enforces loopback/mock hosts.
    pub fn with_approved_external_read_hosts(mut self, allow: bool) -> Self {
        self.allow_approved_external_read_hosts = allow;
        self
    }
}

pub(crate) struct BinanceAdapter {
    transport: BinanceTransport,
}

impl BinanceAdapter {
    /// Layer 3 guard: blocks `BinanceEnv::Prod` and unapproved hosts before transport init.
    pub(crate) fn new(config: BinanceConfig) -> Result<Self, ConnectorError> {
        require_mock_env(config.env)?;
        require_read_origins(
            config.spot_base_url.as_deref(),
            config.linear_base_url.as_deref(),
            config.allow_approved_external_read_hosts,
        )?;
        Ok(Self {
            transport: BinanceTransport::new_for_read_only(config)?,
        })
    }

    pub(crate) async fn balances<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
        fetch_binance_balances(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn quote<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Quote>, ConnectorError> {
        fetch_binance_quote(&self.transport, scope, instrument, clock, deadline).await
    }

    pub(crate) async fn order_book<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: &str,
        limit: Option<u16>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BinanceOrderBookSnapshot>, ConnectorError> {
        fetch_binance_order_book(&self.transport, scope, symbol, limit, clock, deadline).await
    }

    pub(crate) async fn exchange_rules<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BinanceExchangeRule>>, ConnectorError> {
        fetch_binance_exchange_rules(&self.transport, scope, symbol, clock, deadline).await
    }

    pub(crate) async fn positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BinancePositionSnapshot>>, ConnectorError> {
        fetch_binance_positions(&self.transport, scope, symbol, clock, deadline).await
    }

    pub(crate) async fn funding_rate<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BinanceFundingRate>, ConnectorError> {
        fetch_binance_funding_rate(&self.transport, scope, symbol, clock, deadline).await
    }

    pub(crate) async fn open_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BinanceOrderStatusSnapshot>>, ConnectorError> {
        fetch_binance_open_orders(&self.transport, scope, symbol, clock, deadline).await
    }

    pub(crate) async fn order_status<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        lookup: &BinanceOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BinanceOrderStatusSnapshot>, ConnectorError> {
        fetch_binance_order_status(&self.transport, scope, lookup, clock, deadline).await
    }

    pub(crate) async fn my_trades<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        query: &BinanceMyTradesQuery,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BinanceTradeFill>>, ConnectorError> {
        fetch_binance_my_trades(&self.transport, scope, query, clock, deadline).await
    }

    pub(crate) async fn open_algo_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BinanceAlgoOrderSnapshot>>, ConnectorError> {
        fetch_binance_open_algo_orders(&self.transport, scope, symbol, clock, deadline).await
    }

    pub(crate) async fn reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &BinanceReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        reconcile_binance_order(&self.transport, scope, target, ledger, clock, deadline).await
    }
}
