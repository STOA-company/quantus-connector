//! Toss Securities read-only and reconciliation routing methods on [`Broker`].
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use rust_decimal::Decimal;

use crate::{
    adapters::toss::types::{
        TossFundingSnapshot, TossOrderSnapshot, TossPositionSnapshot, TossReconcileTarget,
    },
    core::{ConnectorError, Scope, Venue},
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
    Broker,
};

impl<M> Broker<M> {
    /// Queries Toss US pilot funding snapshot (USD/KRW buying power + positive USD/KRW rate).
    ///
    /// Refused before HTTP unless `scope.market == Market::Us` and `allow_us_pilot == true`.
    pub async fn toss_funding_snapshot<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<TossFundingSnapshot>, ConnectorError> {
        if scope.venue != Venue::Toss {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_toss()?
            .funding_snapshot(scope, clock, deadline)
            .await
    }

    /// Queries Toss KR/US holdings with verbatim deduplication, cross-market collision checks,
    /// and per-symbol sequential sellable allocation preserving exact US fractional quantities.
    pub async fn toss_positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<TossPositionSnapshot>>, ConnectorError> {
        if scope.venue != Venue::Toss {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_toss()?.positions(scope, clock, deadline).await
    }

    /// Queries exact per-symbol sellable quantity (`0` when not held; rejects cross-market collisions).
    pub async fn toss_sellable_quantity<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Decimal>, ConnectorError> {
        if scope.venue != Venue::Toss {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_toss()?
            .sellable_quantity(scope, symbol, clock, deadline)
            .await
    }

    /// Queries Toss open orders (`GET /api/v1/orders?status=OPEN`), rejecting `hasNext == true`.
    pub async fn toss_open_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<TossOrderSnapshot>>, ConnectorError> {
        if scope.venue != Venue::Toss {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_toss()?
            .open_orders(scope, symbol, clock, deadline)
            .await
    }

    /// Reconciles one Toss order against [`OrderLedgerPort`], verifying identity, `quantity <= requested_qty`,
    /// and exact Decimal conservation (`filled + cancelled + remaining == quantity`) before `save_reconcile`.
    pub async fn toss_reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &TossReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        if scope.venue != Venue::Toss {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_toss()?
            .reconcile_order(scope, target, ledger, clock, deadline)
            .await
    }
}
