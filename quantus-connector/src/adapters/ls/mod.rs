//! LS Securities (`ls`) KR/US read-only, reconciliation, and double-evidence order adapter.
pub(crate) mod env;
pub(crate) mod errors;
pub(crate) mod http;
pub(crate) mod http_pages;
pub(crate) mod json;
pub(crate) mod order;
pub(crate) mod order_cancel_ledger;
pub(crate) mod order_client;
pub(crate) mod order_client_id;
pub(crate) mod order_dispatch;
pub(crate) mod order_fingerprint;
pub(crate) mod order_gate;
pub(crate) mod order_ledger;
pub(crate) mod order_preflight;
pub(crate) mod order_validate;
pub(crate) mod order_wire;
pub(crate) mod order_wire_cancel;
pub(crate) mod parse;
pub(crate) mod read;
pub(crate) mod read_orders;
pub(crate) mod read_parse;
pub(crate) mod read_parse_orders;
pub(crate) mod read_parse_orders_us;
pub(crate) mod read_parse_positions;
pub(crate) mod reconcile;
pub(crate) mod reconcile_cancel;
pub(crate) mod reconcile_eval;
#[cfg(test)]
mod reconcile_prod_guard_tests;
pub(crate) mod reconcile_snapshot;
pub(crate) mod reconcile_target;
pub(crate) mod types;

use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::ls::{
        http::LsTransport,
        types::{
            LsAccountVerification, LsConfig, LsOrdersQuery, LsOrdersSnapshot, LsPositionsSnapshot,
            LsQuoteSnapshot, LsReconcileTarget, LsRulesSnapshot,
        },
    },
    core::{BalanceSnapshot, ConnectorError, Instrument, Quote, Scope},
    reconcile::ReconcileSnapshot,
    CancelLedgerPort,
};

pub(crate) struct LsAdapter {
    transport: LsTransport,
}

impl LsAdapter {
    pub(crate) fn new(config: LsConfig, approved: bool) -> Result<Self, ConnectorError> {
        Ok(Self {
            transport: LsTransport::new_read(config, approved)?,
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
    ) -> Result<Observed<LsQuoteSnapshot>, ConnectorError> {
        read::fetch_quote_snapshot(&self.transport, scope, instrument, clock, deadline).await
    }

    pub(crate) async fn rules<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<LsRulesSnapshot>, ConnectorError> {
        read::fetch_rules(&self.transport, scope, instrument, clock, deadline).await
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
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<LsPositionsSnapshot>, ConnectorError> {
        read_orders::fetch_positions(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        query: &LsOrdersQuery,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<LsOrdersSnapshot>, ConnectorError> {
        read_orders::fetch_orders(&self.transport, scope, query, clock, deadline).await
    }

    pub(crate) async fn verify_account<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<LsAccountVerification>, ConnectorError> {
        read::fetch_verify_account(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &LsReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: CancelLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        reconcile::reconcile_order(&self.transport, scope, target, ledger, clock, deadline).await
    }
}

impl<M> crate::Broker<M> {
    /// Reconciles an LS order or cancel link using the parent order history.
    ///
    /// A known result is the parent order's snapshot. Cancel attribution is persisted
    /// separately on the cancel link.
    pub async fn ls_reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &LsReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: CancelLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        self.require_ls()?
            .reconcile_order(scope, target, ledger, clock, deadline)
            .await
    }
}
