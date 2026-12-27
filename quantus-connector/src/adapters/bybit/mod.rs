//! Private Bybit V5 adapter module (Spot + USDT Linear UTA, read-only & guarded writes).
pub(crate) mod auth;
pub(crate) mod env;
pub(crate) mod errors;
pub(crate) mod http;
pub(crate) mod json;
pub(crate) mod order;
pub(crate) mod order_client;
pub(crate) mod order_fingerprint;
pub(crate) mod order_gate;
pub(crate) mod order_ledger;
pub(crate) mod order_wire;
pub(crate) mod read;
pub(crate) mod read_order_parse;
pub(crate) mod read_orders;
pub(crate) mod read_parse;
pub(crate) mod read_position_parse;
pub(crate) mod reconcile;
pub(crate) mod reconcile_eval;
pub(crate) mod types;

use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::bybit::{
        auth::{BybitCredentials, DEFAULT_BYBIT_RECV_WINDOW},
        http::BybitTransport,
        read::{
            fetch_bybit_account_config, fetch_bybit_balances, fetch_bybit_funding_rate_unsupported,
            fetch_bybit_other_account_exposure, fetch_bybit_positions, fetch_bybit_quote,
        },
        read_orders::{fetch_bybit_open_orders, fetch_bybit_order_status},
        reconcile::reconcile_bybit_order,
        types::{
            BybitAccountConfig, BybitFundingRate, BybitOrderLookup, BybitOrderStatusSnapshot,
            BybitOtherAccountExposure, BybitPositionSnapshot, BybitReconcileTarget,
        },
    },
    core::{BalanceSnapshot, ConnectorError, Instrument, Quote, Scope},
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
};

/// Default maximum pagination depth for Bybit V5 paginated read-only endpoints.
pub const DEFAULT_BYBIT_MAX_PAGES: usize = 50;

/// Configuration for the Bybit V5 adapter and guarded order client.
#[derive(Debug)]
pub struct BybitConfig {
    pub base_url: String,
    pub credentials: BybitCredentials,
    pub recv_window: String,
    pub referer: Option<String>,
    pub attribution: Option<crate::BybitRefererCode>,
    pub max_pages: usize,
    pub allow_approved_external_read_hosts: bool,
}

impl BybitConfig {
    pub fn new(base_url: impl Into<String>, credentials: BybitCredentials) -> Self {
        Self {
            base_url: base_url.into(),
            credentials,
            recv_window: DEFAULT_BYBIT_RECV_WINDOW.to_owned(),
            referer: None,
            attribution: None,
            max_pages: DEFAULT_BYBIT_MAX_PAGES,
            allow_approved_external_read_hosts: false,
        }
    }

    pub fn with_recv_window(mut self, recv_window: impl Into<String>) -> Self {
        self.recv_window = recv_window.into();
        self
    }

    pub fn with_referer(mut self, referer: impl Into<String>) -> Self {
        self.referer = Some(referer.into());
        self
    }

    pub fn with_max_pages(mut self, max_pages: usize) -> Self {
        self.max_pages = max_pages;
        self
    }

    /// Opts a read-only (`Broker<ReadOnly>`) adapter into pinned official Bybit HTTPS hosts.
    ///
    /// Ignored by [`crate::BybitOrderClient`], which unconditionally enforces loopback/mock hosts.
    pub fn with_approved_external_read_hosts(mut self, allow: bool) -> Self {
        self.allow_approved_external_read_hosts = allow;
        self
    }
}

pub(crate) struct BybitAdapter {
    transport: BybitTransport,
}

impl BybitAdapter {
    pub(crate) fn new(config: BybitConfig) -> Result<Self, ConnectorError> {
        Ok(Self {
            transport: BybitTransport::new_for_read_only(config)?,
        })
    }

    pub(crate) async fn quote<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Quote>, ConnectorError> {
        fetch_bybit_quote(&self.transport, scope, instrument, clock, deadline).await
    }

    pub(crate) async fn balances<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
        fetch_bybit_balances(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn account_config<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BybitAccountConfig>, ConnectorError> {
        fetch_bybit_account_config(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BybitPositionSnapshot>>, ConnectorError> {
        fetch_bybit_positions(&self.transport, scope, symbol, clock, deadline).await
    }

    pub(crate) async fn other_account_exposure<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BybitOtherAccountExposure>, ConnectorError> {
        fetch_bybit_other_account_exposure(&self.transport, scope, clock, deadline).await
    }

    pub(crate) fn funding_rate(
        &self,
        scope: &Scope,
        symbol: &str,
    ) -> Result<Observed<BybitFundingRate>, ConnectorError> {
        fetch_bybit_funding_rate_unsupported(scope, symbol)
    }

    pub(crate) async fn order_status<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        lookup: &BybitOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BybitOrderStatusSnapshot>, ConnectorError> {
        fetch_bybit_order_status(&self.transport, scope, lookup, clock, deadline).await
    }

    pub(crate) async fn open_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BybitOrderStatusSnapshot>>, ConnectorError> {
        fetch_bybit_open_orders(&self.transport, scope, symbol, clock, deadline).await
    }

    pub(crate) async fn reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &BybitReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        reconcile_bybit_order(&self.transport, scope, target, ledger, clock, deadline).await
    }
}
