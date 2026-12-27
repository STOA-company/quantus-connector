//! DB Securities (`dbfi`) KR/US read-only and reconciliation routing methods on [`Broker`].
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::dbfi::types::{
        DbfiHistoryQuery, DbfiOrderBookSnapshot, DbfiOrderableQuery, DbfiOrderableSnapshot,
        DbfiOrdersSnapshot, DbfiPositionsSnapshot, DbfiReconcileTarget,
    },
    core::{ConnectorError, Instrument, Scope},
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
    Broker,
};

impl<M> Broker<M> {
    /// Queries DBFI KR (`/quote/kr-stock/inquiry/orderbook`) or US (`/quote/overseas-stock/inquiry/orderbook`) order book.
    pub async fn dbfi_order_book<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<DbfiOrderBookSnapshot>, ConnectorError> {
        self.require_dbfi()?
            .order_book(scope, instrument, clock, deadline)
            .await
    }

    /// Queries DBFI KR or US buying power and orderable quantity (`/able-orderqty`).
    pub async fn dbfi_orderable_quantity<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        query: &DbfiOrderableQuery,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<DbfiOrderableSnapshot>, ConnectorError> {
        self.require_dbfi()?
            .orderable_quantity(scope, query, clock, deadline)
            .await
    }

    /// Queries paginated DBFI KR (`balance`) or US (`balance-margin`) equity holdings.
    pub async fn dbfi_positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<DbfiPositionsSnapshot>, ConnectorError> {
        self.require_dbfi()?.positions(scope, clock, deadline).await
    }

    /// Queries paginated DBFI KR or US unfilled open orders (`transaction-history` unfilled filter).
    pub async fn dbfi_open_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<DbfiOrdersSnapshot>, ConnectorError> {
        self.require_dbfi()?
            .open_orders(scope, symbol, clock, deadline)
            .await
    }

    /// Queries paginated DBFI KR (`CSPAQ04800`) or US (`CAZCQ00100`) transaction history.
    pub async fn dbfi_transaction_history<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        query: &DbfiHistoryQuery,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<DbfiOrdersSnapshot>, ConnectorError> {
        self.require_dbfi()?
            .transaction_history(scope, query, clock, deadline)
            .await
    }

    /// Reconciles one DBFI KR or US order across all `cont_yn`-complete pages, verifying
    /// exact conservation and fill monotonicity before calling `OrderLedgerPort::save_reconcile`.
    pub async fn dbfi_reconcile_order<L, C>(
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
        self.require_dbfi()?
            .reconcile_order(scope, target, ledger, clock, deadline)
            .await
    }
}
