//! DB Securities (`dbfi` / `dbsec`) KR/US read-only, reconcile, and double-evidence order adapter.
pub(crate) mod env;
pub(crate) mod errors;
pub(crate) mod http;
pub(crate) mod json;
pub(crate) mod order;
pub(crate) mod order_client;
pub(crate) mod order_fingerprint;
pub(crate) mod order_gate;
pub(crate) mod order_ledger;
pub(crate) mod order_validate;
pub(crate) mod order_wire;
pub(crate) mod read;
pub(crate) mod read_history;
pub(crate) mod read_parse;
pub(crate) mod read_parse_account;
pub(crate) mod read_parse_orders;
pub(crate) mod read_parse_quote;
pub(crate) mod reconcile;
pub(crate) mod reconcile_eval;
pub(crate) mod reconcile_snapshot;
pub(crate) mod types;

#[cfg(test)]
mod http_read_path_tests;

use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::dbfi::{
        env::{require_mock_env, validate_read_origin_host},
        http::DbfiTransport,
        types::{
            DbfiConfig, DbfiHistoryQuery, DbfiOrderBookSnapshot, DbfiOrderableQuery,
            DbfiOrderableSnapshot, DbfiOrdersSnapshot, DbfiPositionsSnapshot, DbfiReconcileTarget,
        },
    },
    core::{normalize_origin, BalanceSnapshot, ConnectorError, Instrument, Quote, Scope},
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
};

const ADAPTER_ORIGIN_SAMPLE: &str = "/api/v1/quote/kr-stock/inquiry/price";

pub(crate) struct DbfiAdapter {
    transport: DbfiTransport,
}

impl DbfiAdapter {
    /// Layer 3 construction guard: blocks `DbfiEnv::Prod` and unapproved hosts before transport init.
    pub(crate) fn new(config: DbfiConfig) -> Result<Self, ConnectorError> {
        require_mock_env(config.env)?;
        let origin = normalize_origin(&config.base_url, ADAPTER_ORIGIN_SAMPLE)?;
        validate_read_origin_host(&origin, config.allow_approved_external_read_hosts)?;
        Ok(Self {
            transport: DbfiTransport::new_for_read_only(config)?,
        })
    }

    pub(crate) async fn quote<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Quote>, ConnectorError> {
        read::fetch_quote(&self.transport, scope, instrument, clock, deadline).await
    }

    pub(crate) async fn order_book<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<DbfiOrderBookSnapshot>, ConnectorError> {
        read::fetch_order_book(&self.transport, scope, instrument, clock, deadline).await
    }

    pub(crate) async fn balances<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
        read::fetch_balances(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn orderable_quantity<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        query: &DbfiOrderableQuery,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<DbfiOrderableSnapshot>, ConnectorError> {
        read::fetch_orderable_quantity(&self.transport, scope, query, clock, deadline).await
    }

    pub(crate) async fn positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<DbfiPositionsSnapshot>, ConnectorError> {
        read_history::fetch_positions(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn open_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<DbfiOrdersSnapshot>, ConnectorError> {
        read_history::fetch_open_orders(&self.transport, scope, symbol, clock, deadline).await
    }

    pub(crate) async fn transaction_history<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        query: &DbfiHistoryQuery,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<DbfiOrdersSnapshot>, ConnectorError> {
        read_history::fetch_transaction_history(&self.transport, scope, query, clock, deadline)
            .await
    }

    pub(crate) async fn reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &DbfiReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        reconcile::reconcile_order(&self.transport, scope, target, ledger, clock, deadline).await
    }
}
