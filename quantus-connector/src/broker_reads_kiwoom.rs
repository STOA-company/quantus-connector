//! Kiwoom KR/US read-only and reconciliation routing methods on [`Broker`].
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::kiwoom::types::{
        KiwoomOpenOrdersSnapshot, KiwoomOrderLookup, KiwoomOrderRow, KiwoomPositionQueryType,
        KiwoomPositionsSnapshot, KiwoomQuoteSnapshot, KiwoomReconcileTarget,
    },
    core::{ConnectorError, Instrument, Scope},
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
    Broker,
};

impl<M> Broker<M> {
    /// Queries Kiwoom KR (`ka10001`+`ka10004`) or US (`usa20100`+`usa20101`) quote with best book
    /// (crossed book cleared) and fail-closed US trading halt status.
    pub async fn kiwoom_quote<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KiwoomQuoteSnapshot>, ConnectorError> {
        self.require_kiwoom()?
            .quote_snapshot(scope, instrument, clock, deadline)
            .await
    }

    /// Queries paginated Kiwoom KR (`kt00018`) or US (`ust21070`) holdings.
    pub async fn kiwoom_positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        query_type: Option<KiwoomPositionQueryType>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KiwoomPositionsSnapshot>, ConnectorError> {
        self.require_kiwoom()?
            .positions(scope, query_type, clock, deadline)
            .await
    }

    /// Queries paginated Kiwoom KR (`ka10075`) or US (`ust21050`) open orders.
    pub async fn kiwoom_open_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KiwoomOpenOrdersSnapshot>, ConnectorError> {
        self.require_kiwoom()?
            .open_orders(scope, symbol, clock, deadline)
            .await
    }

    /// Queries single Kiwoom KR (`kt00007`) or US (`ust21150`) order status across all pages.
    pub async fn kiwoom_order_status<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        lookup: &KiwoomOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KiwoomOrderRow>, ConnectorError> {
        self.require_kiwoom()?
            .order_status(scope, lookup, clock, deadline)
            .await
    }

    /// Reconciles one Kiwoom KR (`kt00007`) or US (`ust21150`) order with exact conservation
    /// checks and persists the verified snapshot into `ledger`.
    pub async fn kiwoom_reconcile_order<L, C>(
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
        self.require_kiwoom()?
            .reconcile_order(scope, target, ledger, clock, deadline)
            .await
    }
}
