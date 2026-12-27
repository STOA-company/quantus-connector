//! GRVT read-only and reconciliation routing methods on [`Broker`].
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::grvt::{
        read::{GrvtOrderLookup, GrvtOrderStatusSnapshot, GrvtPerpState},
        reconcile::GrvtReconcileTarget,
    },
    core::{ConnectorError, Scope, Venue},
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
    Broker,
};

impl<M> Broker<M> {
    /// Queries measured GRVT perpetual leverage, margin mode, position, and pending order IDs.
    pub async fn grvt_perp_state<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<GrvtPerpState>, ConnectorError> {
        if scope.venue != Venue::Grvt {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_grvt()?
            .perp_state(scope, symbol, clock, deadline)
            .await
    }

    /// Queries single GRVT order status over `POST /full/v1/order`.
    pub async fn grvt_order_status<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        lookup: &GrvtOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<GrvtOrderStatusSnapshot>, ConnectorError> {
        if scope.venue != Venue::Grvt {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_grvt()?
            .order_status(scope, lookup, clock, deadline)
            .await
    }

    /// Queries GRVT open orders over `POST /full/v1/open_orders`.
    pub async fn grvt_open_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<GrvtOrderStatusSnapshot>>, ConnectorError> {
        if scope.venue != Venue::Grvt {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_grvt()?
            .open_orders(scope, instrument, clock, deadline)
            .await
    }

    /// Reconciles one GRVT order across `/full/v1/order` + paginated `/full/v1/fill_history`,
    /// verifies exact Decimal conservation, and persists the snapshot into `ledger`.
    pub async fn grvt_reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &GrvtReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        if scope.venue != Venue::Grvt {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_grvt()?
            .reconcile_order(scope, target, ledger, clock, deadline)
            .await
    }
}
