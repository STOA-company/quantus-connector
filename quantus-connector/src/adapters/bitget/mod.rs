//! Private Bitget V2 (Classic) & V3 (UTA) adapter module (Spot + USDT Linear perp).
pub(crate) mod auth;
pub(crate) mod env;
pub(crate) mod errors;
pub(crate) mod http;
pub(crate) mod json;
pub(crate) mod order;
pub(crate) mod order_algo;
pub(crate) mod order_client;
pub(crate) mod order_client_algo;
pub(crate) mod order_fingerprint;
pub(crate) mod order_gate;
pub(crate) mod order_ledger;
pub(crate) mod order_ledger_algo;
pub(crate) mod order_ledger_finish;
pub(crate) mod order_reply;
pub(crate) mod order_validate;
pub(crate) mod order_wire;
pub(crate) mod read;
pub(crate) mod read_account_parse;
pub(crate) mod read_order_parse;
pub(crate) mod read_orders;
pub(crate) mod read_parse;
pub(crate) mod read_trade_parse;
pub(crate) mod read_types;
pub(crate) mod reconcile;
pub(crate) mod reconcile_eval;
pub(crate) mod types;
pub(crate) mod uta_equity;

use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::bitget::{
        auth::BitgetCredentials,
        http::BitgetTransport,
        read::{
            fetch_bitget_balances, fetch_bitget_exchange_rules, fetch_bitget_funding_rate,
            fetch_bitget_leverage, fetch_bitget_positions, fetch_bitget_quote,
        },
        read_orders::{
            fetch_bitget_attached_algo_orders, fetch_bitget_my_trades, fetch_bitget_open_orders,
            fetch_bitget_order_status,
        },
        reconcile::reconcile_bitget_order,
        types::{
            BitgetAccountMode, BitgetAlgoOrderSnapshot, BitgetFundingRate, BitgetLeverageSnapshot,
            BitgetMarginMode, BitgetMarketRule, BitgetMyTradesQuery, BitgetOrderLookup,
            BitgetOrderStatusSnapshot, BitgetPositionSnapshot, BitgetReconcileTarget,
            BitgetTradeFill,
        },
    },
    core::{BalanceSnapshot, ConnectorError, Instrument, Quote, Scope},
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
};

/// Default maximum pagination depth for Bitget paginated read-only endpoints.
pub const DEFAULT_BITGET_MAX_PAGES: usize = 50;

/// Configuration for the Bitget V2/V3 adapter and guarded order client.
#[derive(Debug)]
pub struct BitgetConfig {
    pub base_url: String,
    pub credentials: BitgetCredentials,
    /// When `true`, sends `paptrading: 1` on every signed call (spot & linear),
    /// uses `SUSDT-FUTURES` + `S{base}S{quote}` for linear, and disables UTA V3 auto-switch.
    pub demo: bool,
    pub account_mode: BitgetAccountMode,
    /// Optional API broker code sent via `X-CHANNEL-API-CODE`.
    pub broker_id: Option<String>,
    pub max_pages: usize,
    /// Opts a read-only (`Broker<ReadOnly>`) adapter into pinned `https://api.bitget.com`.
    /// Unconditionally ignored by [`crate::BitgetOrderClient`].
    pub allow_approved_external_read_hosts: bool,
}

impl BitgetConfig {
    pub fn new(base_url: impl Into<String>, credentials: BitgetCredentials) -> Self {
        Self {
            base_url: base_url.into(),
            credentials,
            demo: false,
            account_mode: BitgetAccountMode::ClassicAuto,
            broker_id: None,
            max_pages: DEFAULT_BITGET_MAX_PAGES,
            allow_approved_external_read_hosts: false,
        }
    }

    pub fn with_demo(mut self, demo: bool) -> Self {
        self.demo = demo;
        self
    }

    pub fn with_account_mode(mut self, account_mode: BitgetAccountMode) -> Self {
        self.account_mode = account_mode;
        self
    }

    pub fn with_broker_id(mut self, broker_id: impl Into<String>) -> Self {
        self.broker_id = Some(broker_id.into());
        self
    }

    pub fn with_max_pages(mut self, max_pages: usize) -> Self {
        self.max_pages = max_pages;
        self
    }

    /// Opts a read-only (`Broker<ReadOnly>`) adapter into pinned official Bitget HTTPS hosts.
    ///
    /// Ignored by [`crate::BitgetOrderClient`], which unconditionally enforces loopback/mock hosts.
    pub fn with_approved_external_read_hosts(mut self, allow: bool) -> Self {
        self.allow_approved_external_read_hosts = allow;
        self
    }
}

pub(crate) struct BitgetAdapter {
    transport: BitgetTransport,
}

impl BitgetAdapter {
    pub(crate) fn new(config: BitgetConfig) -> Result<Self, ConnectorError> {
        Ok(Self {
            transport: BitgetTransport::new_for_read_only(config)?,
        })
    }

    pub(crate) fn is_uta_active(&self) -> bool {
        self.transport.is_uta()
    }

    pub(crate) fn http_attempts(&self) -> usize {
        self.transport.http_attempts()
    }

    pub(crate) async fn quote<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Quote>, ConnectorError> {
        fetch_bitget_quote(&self.transport, scope, instrument, clock, deadline).await
    }

    pub(crate) async fn balances<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
        fetch_bitget_balances(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn exchange_rules<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BitgetMarketRule>>, ConnectorError> {
        fetch_bitget_exchange_rules(&self.transport, scope, symbol, clock, deadline).await
    }

    pub(crate) async fn funding_rate<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BitgetFundingRate>, ConnectorError> {
        fetch_bitget_funding_rate(&self.transport, scope, symbol, clock, deadline).await
    }

    pub(crate) async fn positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BitgetPositionSnapshot>>, ConnectorError> {
        fetch_bitget_positions(&self.transport, scope, symbol, clock, deadline).await
    }

    pub(crate) async fn leverage<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: &str,
        requested_mode: BitgetMarginMode,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BitgetLeverageSnapshot>, ConnectorError> {
        fetch_bitget_leverage(
            &self.transport,
            scope,
            symbol,
            requested_mode,
            clock,
            deadline,
        )
        .await
    }

    pub(crate) async fn order_status<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        lookup: &BitgetOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BitgetOrderStatusSnapshot>, ConnectorError> {
        fetch_bitget_order_status(&self.transport, scope, lookup, clock, deadline).await
    }

    pub(crate) async fn open_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BitgetOrderStatusSnapshot>>, ConnectorError> {
        fetch_bitget_open_orders(&self.transport, scope, symbol, clock, deadline).await
    }

    pub(crate) async fn my_trades<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        query: &BitgetMyTradesQuery,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BitgetTradeFill>>, ConnectorError> {
        fetch_bitget_my_trades(&self.transport, scope, query, clock, deadline).await
    }

    pub(crate) async fn attached_algo_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BitgetAlgoOrderSnapshot>>, ConnectorError> {
        fetch_bitget_attached_algo_orders(&self.transport, scope, symbol, clock, deadline).await
    }

    pub(crate) async fn reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &BitgetReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        reconcile_bitget_order(&self.transport, scope, target, ledger, clock, deadline).await
    }
}
