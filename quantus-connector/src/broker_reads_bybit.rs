//! Bybit V5 read-only and reconciliation routing methods on [`Broker`].
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::bybit::types::{
        BybitAccountConfig, BybitFundingRate, BybitOrderLookup, BybitOrderStatusSnapshot,
        BybitOtherAccountExposure, BybitPositionSnapshot, BybitReconcileTarget,
    },
    core::{ConnectorError, Scope, Venue},
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
    Broker,
};

impl<M> Broker<M> {
    /// Queries Bybit V5 UTA account info (`GET /v5/account/info`) and rejects retired classic accounts.
    pub async fn bybit_account_config<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BybitAccountConfig>, ConnectorError> {
        if scope.venue != Venue::Bybit {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_bybit()?
            .account_config(scope, clock, deadline)
            .await
    }

    /// Queries open Bybit V5 USDT-linear positions (`size != 0`) using account-level `marginMode`.
    pub async fn bybit_positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BybitPositionSnapshot>>, ConnectorError> {
        if scope.venue != Venue::Bybit {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_bybit()?
            .positions(scope, symbol, clock, deadline)
            .await
    }

    /// Queries Bybit V5 USDC-linear and inverse open positions and open orders across all pages.
    pub async fn bybit_other_account_exposure<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BybitOtherAccountExposure>, ConnectorError> {
        if scope.venue != Venue::Bybit {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_bybit()?
            .other_account_exposure(scope, clock, deadline)
            .await
    }

    /// Explicitly rejects Bybit funding rate lookup with zero HTTP calls (baseline unsupported).
    pub async fn bybit_funding_rate(
        &self,
        scope: &Scope,
        symbol: &str,
    ) -> Result<Observed<BybitFundingRate>, ConnectorError> {
        if scope.venue != Venue::Bybit {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_bybit()?.funding_rate(scope, symbol)
    }

    /// Queries single Bybit V5 order status over `/v5/order/realtime` with fallback to `/v5/order/history`.
    pub async fn bybit_order_status<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        lookup: &BybitOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BybitOrderStatusSnapshot>, ConnectorError> {
        if scope.venue != Venue::Bybit {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_bybit()?
            .order_status(scope, lookup, clock, deadline)
            .await
    }

    /// Queries all paginated Bybit V5 open orders over `GET /v5/order/realtime`.
    pub async fn bybit_open_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BybitOrderStatusSnapshot>>, ConnectorError> {
        if scope.venue != Venue::Bybit {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_bybit()?
            .open_orders(scope, symbol, clock, deadline)
            .await
    }

    /// Reconciles one Bybit V5 order across order status + paginated `/v5/execution/list`,
    /// verifies exact Decimal conservation, and persists the snapshot into `ledger`.
    pub async fn bybit_reconcile_order<L, C>(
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
        if scope.venue != Venue::Bybit {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_bybit()?
            .reconcile_order(scope, target, ledger, clock, deadline)
            .await
    }
}
