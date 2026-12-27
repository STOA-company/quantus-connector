//! Kiwoom Securities (`kiwoom`) REST KR/US adapter: TR profile separation, read-only & guarded writes.
pub(crate) mod auth;
mod cancel_journal;
pub(crate) mod env;
pub(crate) mod errors;
pub(crate) mod http;
pub(crate) mod json;
pub(crate) mod order;
pub(crate) mod order_cancel;
pub(crate) mod order_cancel_wire;
pub(crate) mod order_client;
pub(crate) mod order_fingerprint;
pub(crate) mod order_gate;
pub(crate) mod order_wire;
pub(crate) mod parse;
pub(crate) mod read;
pub(crate) mod read_kr_list;
pub(crate) mod read_types;
pub(crate) mod read_us;
pub(crate) mod read_us_orders;
pub(crate) mod reconcile;
mod reconcile_cancel;
pub(crate) mod reconcile_eval;
#[cfg(test)]
mod reconcile_prod_guard_tests;
pub(crate) mod reconcile_snapshot;
pub(crate) mod types;

#[cfg(test)]
mod http_read_path_tests;

use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::kiwoom::{
        env::require_mock_env,
        http::KiwoomTransport,
        types::{
            KiwoomConfig, KiwoomOpenOrdersSnapshot, KiwoomOrderLookup, KiwoomOrderRow,
            KiwoomPositionQueryType, KiwoomPositionsSnapshot, KiwoomQuoteSnapshot,
            KiwoomReconcileTarget,
        },
    },
    core::{BalanceSnapshot, ConnectorError, Instrument, Quote, Scope},
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
};

pub(crate) struct KiwoomAdapter {
    transport: KiwoomTransport,
}

impl KiwoomAdapter {
    pub(crate) fn new(config: KiwoomConfig, approved: bool) -> Result<Self, ConnectorError> {
        // The transport refuses Prod without approval and every origin outside the pinned hosts.
        Ok(Self {
            transport: KiwoomTransport::new_read(config, approved)?,
        })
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
        read::fetch_quote(&self.transport, scope, instrument, clock, deadline).await
    }

    pub(crate) async fn quote_snapshot<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KiwoomQuoteSnapshot>, ConnectorError> {
        read::fetch_quote_snapshot(&self.transport, scope, instrument, clock, deadline).await
    }

    pub(crate) async fn balances<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
        read::fetch_balances(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        query_type: Option<KiwoomPositionQueryType>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KiwoomPositionsSnapshot>, ConnectorError> {
        read::fetch_positions(&self.transport, scope, query_type, clock, deadline).await
    }

    pub(crate) async fn open_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KiwoomOpenOrdersSnapshot>, ConnectorError> {
        read::fetch_open_orders(&self.transport, scope, symbol, clock, deadline).await
    }

    pub(crate) async fn order_status<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        lookup: &KiwoomOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KiwoomOrderRow>, ConnectorError> {
        reconcile::fetch_order_status(&self.transport, scope, lookup, clock, deadline).await
    }

    pub(crate) async fn reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &KiwoomReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        // An approved production handle reads balances only. Order settlement stays closed.
        require_mock_env(self.transport.env)?;
        reconcile::reconcile_order(
            &self.transport,
            scope,
            target,
            ledger,
            clock,
            deadline,
            None,
        )
        .await
    }
}
