//! NH Securities (`NH PLUG` / `N2 PLUG`) KR/US reads and guarded writes.
pub(crate) mod auth;
pub(crate) mod auth_parse;
pub(crate) mod calendar;
pub(crate) mod env;
pub(crate) mod errors;
pub(crate) mod http;
pub(crate) mod http_paging;
mod http_write;
pub(crate) mod json;
pub(crate) mod mock_origin;
pub(crate) mod read;
pub(crate) mod read_balance;
pub(crate) mod read_orders;
pub(crate) mod read_orders_parse;
pub(crate) mod read_parse;
pub(crate) mod read_positions;
pub(crate) mod types;

pub(crate) mod errors_classify;
#[cfg(test)]
mod official_mock_guard_tests;
#[cfg(test)]
mod official_mock_scope_tests;
pub(crate) mod order;
pub(crate) mod order_client;
pub(crate) mod order_fingerprint;
pub(crate) mod order_gate;
pub(crate) mod order_ledger;
mod order_ledger_cancel;
mod order_parse;
pub(crate) mod order_validate;
pub(crate) mod order_wire;
pub(crate) mod order_wire_reply;
pub(crate) mod reconcile;
pub(crate) mod reconcile_cancel;
pub(crate) mod reconcile_eval;
mod reconcile_kr_daily;
pub(crate) mod reconcile_kr_scope;
#[cfg(test)]
mod reconcile_kr_scope_tests;
#[cfg(test)]
mod reconcile_prod_guard_tests;
pub(crate) mod reconcile_snapshot;

use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::nh::{
        http::NhTransport,
        types::{
            NhCancelReconcileTarget, NhConfig, NhOrdersSnapshot, NhPositionsSnapshot,
            NhQuoteSnapshot, NhReconcileTarget,
        },
    },
    core::{BalanceSnapshot, ConnectorError, Instrument, Quote, Scope},
    CancelLedgerPort, OrderLedgerPort, ReconcileSnapshot,
};

/// Read-only NH Securities (`NH PLUG` / `N2 PLUG`) KR/US adapter owned by `Broker<ReadOnly>`.
pub(crate) struct NhAdapter {
    transport: NhTransport,
}

impl NhAdapter {
    pub(crate) fn new(config: NhConfig, approved: bool) -> Result<Self, ConnectorError> {
        Ok(Self {
            transport: NhTransport::new_read(config, approved)?,
        })
    }

    pub(crate) fn http_attempts(&self) -> usize {
        self.transport.http_attempts()
    }

    pub(crate) async fn verify_account<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<String>, ConnectorError> {
        read::verify_account(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn quote<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Quote>, ConnectorError> {
        read::quote(&self.transport, scope, instrument, clock, deadline).await
    }

    pub(crate) async fn quote_snapshot<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<NhQuoteSnapshot>, ConnectorError> {
        read::quote_snapshot(&self.transport, scope, instrument, clock, deadline).await
    }

    pub(crate) async fn balances<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
        read_balance::balances(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<NhPositionsSnapshot>, ConnectorError> {
        read_positions::positions(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        trade_date: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<NhOrdersSnapshot>, ConnectorError> {
        read_orders::orders(&self.transport, scope, symbol, trade_date, clock, deadline).await
    }
    pub(crate) async fn reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &NhReconcileTarget,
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

    pub(crate) async fn reconcile_unknown_cancel<L, C>(
        &self,
        scope: &Scope,
        target: &NhCancelReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: CancelLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        reconcile_cancel::reconcile_unknown_cancel(
            &self.transport,
            scope,
            target,
            ledger,
            clock,
            deadline,
        )
        .await
    }
}
