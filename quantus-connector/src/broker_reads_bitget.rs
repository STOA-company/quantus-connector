//! Bitget V2/V3 read-only and reconciliation routing methods on [`Broker`].
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::bitget::types::{
        BitgetAlgoOrderSnapshot, BitgetFundingRate, BitgetLeverageSnapshot, BitgetMarginMode,
        BitgetMarketRule, BitgetMyTradesQuery, BitgetOrderLookup, BitgetOrderStatusSnapshot,
        BitgetPositionSnapshot, BitgetReconcileTarget, BitgetTradeFill,
    },
    core::{ConnectorError, Scope, Venue},
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
    Broker,
};

impl<M> Broker<M> {
    /// Returns whether the configured Bitget read adapter is currently routing to UTA V3.
    pub fn bitget_is_uta_active(&self) -> Result<bool, ConnectorError> {
        Ok(self.require_bitget()?.is_uta_active())
    }

    /// Returns total outbound HTTP attempts issued by the configured Bitget read adapter.
    pub fn bitget_http_attempts(&self) -> Result<usize, ConnectorError> {
        Ok(self.require_bitget()?.http_attempts())
    }

    /// Queries Bitget Spot (`/api/v2/spot/public/symbols`) or Linear (`/api/v2/mix/market/contracts`) rules.
    pub async fn bitget_exchange_rules<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BitgetMarketRule>>, ConnectorError> {
        if scope.venue != Venue::Bitget {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_bitget()?
            .exchange_rules(scope, symbol, clock, deadline)
            .await
    }

    /// Queries Bitget Linear funding rate (`/api/v2/mix/market/current-fund-rate`; Spot rejected with 0 HTTP).
    pub async fn bitget_funding_rate<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BitgetFundingRate>, ConnectorError> {
        if scope.venue != Venue::Bitget {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_bitget()?
            .funding_rate(scope, symbol, clock, deadline)
            .await
    }

    /// Queries open Bitget USDT-linear positions (`total != 0`, Classic V2 with UTA V3 `40085` fallback).
    pub async fn bitget_positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BitgetPositionSnapshot>>, ConnectorError> {
        if scope.venue != Venue::Bitget {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_bitget()?
            .positions(scope, symbol, clock, deadline)
            .await
    }

    /// Queries Classic V2 symbol-level margin mode and leverage (`GET /api/v2/mix/account/account`).
    pub async fn bitget_leverage<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: &str,
        requested_mode: BitgetMarginMode,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BitgetLeverageSnapshot>, ConnectorError> {
        if scope.venue != Venue::Bitget {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_bitget()?
            .leverage(scope, symbol, requested_mode, clock, deadline)
            .await
    }

    /// Queries single Bitget order status (exactly one of `order_id` or `client_oid`; UTA V3 fallback).
    pub async fn bitget_order_status<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        lookup: &BitgetOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BitgetOrderStatusSnapshot>, ConnectorError> {
        if scope.venue != Venue::Bitget {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_bitget()?
            .order_status(scope, lookup, clock, deadline)
            .await
    }

    /// Queries open Bitget Spot/Linear orders (Classic V2 with UTA V3 `40085` fallback).
    pub async fn bitget_open_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BitgetOrderStatusSnapshot>>, ConnectorError> {
        if scope.venue != Venue::Bitget {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_bitget()?
            .open_orders(scope, symbol, clock, deadline)
            .await
    }

    /// Queries Bitget Spot/Linear account fills (Classic V2 with UTA V3 `40085` fallback).
    pub async fn bitget_my_trades<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        query: &BitgetMyTradesQuery,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BitgetTradeFill>>, ConnectorError> {
        if scope.venue != Venue::Bitget {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_bitget()?
            .my_trades(scope, query, clock, deadline)
            .await
    }

    /// Queries paginated Linear Classic V2 pending TP/SL plan orders (`orders-plan-pending`).
    pub async fn bitget_attached_algo_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BitgetAlgoOrderSnapshot>>, ConnectorError> {
        if scope.venue != Venue::Bitget {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_bitget()?
            .attached_algo_orders(scope, symbol, clock, deadline)
            .await
    }

    /// Reconciles one Bitget order across order status + fills and persists exact conservation.
    pub async fn bitget_reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &BitgetReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        if scope.venue != Venue::Bitget {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_bitget()?
            .reconcile_order(scope, target, ledger, clock, deadline)
            .await
    }
}
