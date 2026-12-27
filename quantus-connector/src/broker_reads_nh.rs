//! NH Securities (`nh`) KR/US read-only routing methods on [`Broker`].
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::nh::types::{
        NhCancelReconcileTarget, NhOrdersSnapshot, NhPositionsSnapshot, NhQuoteSnapshot,
        NhReconcileTarget,
    },
    core::{ConnectorError, Instrument, Scope},
    Broker, CancelLedgerPort, OrderLedgerPort, ReconcileSnapshot,
};

impl<M> Broker<M> {
    /// Verifies NH account ownership and mock `acct_type == "03"` via `POST /n2/acctinfo`.
    pub async fn nh_verify_account<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<String>, ConnectorError> {
        self.require_nh()?
            .verify_account(scope, clock, deadline)
            .await
    }

    /// Queries NH KR (`/krstock/quote/v1/currentPrice`) or US (`/gbstock/quote/v1/current`)
    /// quote snapshot with crossed bid/ask cleared.
    pub async fn nh_quote<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<NhQuoteSnapshot>, ConnectorError> {
        self.require_nh()?
            .quote_snapshot(scope, instrument, clock, deadline)
            .await
    }

    /// Queries paginated NH KR (`balance` + `sellableQuantity`) or US (`balance`) positions.
    pub async fn nh_positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<NhPositionsSnapshot>, ConnectorError> {
        self.require_nh()?.positions(scope, clock, deadline).await
    }

    /// Queries paginated NH KR (`dailyOrderExecution`) or US (`unexecuted`) orders.
    pub async fn nh_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        trade_date: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<NhOrdersSnapshot>, ConnectorError> {
        self.require_nh()?
            .orders(scope, symbol, trade_date, clock, deadline)
            .await
    }
}

impl Broker<crate::ReadOnly> {
    /// Reconciles one original order using NH's complete KR or US inquiry and saves its snapshot.
    pub async fn nh_reconcile_order<L: OrderLedgerPort + ?Sized, C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        target: &NhReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError> {
        self.require_nh()?
            .reconcile_order(scope, target, ledger, clock, deadline)
            .await
    }

    /// Reconciles an accepted or unknown NH cancel using its linked parent order.
    ///
    /// Returns the parent snapshot after the cancel is consumed or superseded by parent closure.
    /// The cancel link holds the durable attribution and terminal state.
    pub async fn nh_reconcile_unknown_cancel<L: CancelLedgerPort + ?Sized, C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        target: &NhCancelReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError> {
        self.require_nh()?
            .reconcile_unknown_cancel(scope, target, ledger, clock, deadline)
            .await
    }
}
