//! Binance Spot/Linear read-only and reconciliation routing methods on [`Broker`].
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::binance::{
        read_types::{
            BinanceAlgoOrderSnapshot, BinanceMyTradesQuery, BinanceOrderLookup,
            BinanceOrderStatusSnapshot, BinanceReconcileTarget, BinanceTradeFill,
        },
        types::{
            BinanceExchangeRule, BinanceFundingRate, BinanceOrderBookSnapshot,
            BinancePositionSnapshot,
        },
    },
    core::{ConnectorError, Scope, Venue},
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
    Broker,
};

impl<M> Broker<M> {
    /// Queries Binance Spot (`/api/v3/depth`) or Linear (`/fapi/v1/depth`) order book depth.
    pub async fn binance_order_book<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: &str,
        limit: Option<u16>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BinanceOrderBookSnapshot>, ConnectorError> {
        if scope.venue != Venue::Binance {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_binance()?
            .order_book(scope, symbol, limit, clock, deadline)
            .await
    }

    /// Queries Binance Spot (`/api/v3/exchangeInfo`) or Linear (`/fapi/v1/exchangeInfo`) filter rules.
    pub async fn binance_exchange_rules<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BinanceExchangeRule>>, ConnectorError> {
        if scope.venue != Venue::Binance {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_binance()?
            .exchange_rules(scope, symbol, clock, deadline)
            .await
    }

    /// Queries non-zero Binance Linear positions (`GET /fapi/v2/positionRisk`; Spot rejected with 0 HTTP).
    pub async fn binance_positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BinancePositionSnapshot>>, ConnectorError> {
        if scope.venue != Venue::Binance {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_binance()?
            .positions(scope, symbol, clock, deadline)
            .await
    }

    /// Queries Binance Linear funding rate (`GET /fapi/v1/premiumIndex`; Spot rejected with 0 HTTP).
    pub async fn binance_funding_rate<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BinanceFundingRate>, ConnectorError> {
        if scope.venue != Venue::Binance {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_binance()?
            .funding_rate(scope, symbol, clock, deadline)
            .await
    }

    /// Queries open Binance Spot (`/api/v3/openOrders`) or Linear (`/fapi/v1/openOrders`) orders.
    pub async fn binance_open_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BinanceOrderStatusSnapshot>>, ConnectorError> {
        if scope.venue != Venue::Binance {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_binance()?
            .open_orders(scope, symbol, clock, deadline)
            .await
    }

    /// Queries a single Binance Spot (`/api/v3/order`) or Linear (`/fapi/v1/order`) order status.
    pub async fn binance_order_status<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        lookup: &BinanceOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BinanceOrderStatusSnapshot>, ConnectorError> {
        if scope.venue != Venue::Binance {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_binance()?
            .order_status(scope, lookup, clock, deadline)
            .await
    }

    /// Queries Binance Spot (`/api/v3/myTrades`) or Linear (`/fapi/v1/userTrades`) account fills.
    pub async fn binance_my_trades<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        query: &BinanceMyTradesQuery,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BinanceTradeFill>>, ConnectorError> {
        if scope.venue != Venue::Binance {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_binance()?
            .my_trades(scope, query, clock, deadline)
            .await
    }

    /// Queries open Binance Linear conditional protective exits (`GET /fapi/v1/openAlgoOrders`).
    pub async fn binance_open_algo_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<BinanceAlgoOrderSnapshot>>, ConnectorError> {
        if scope.venue != Venue::Binance {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_binance()?
            .open_algo_orders(scope, symbol, clock, deadline)
            .await
    }

    /// Reconciles one Binance order across order status + myTrades/userTrades, checks exact Decimal
    /// conservation and fill monotonicity, and persists the verified snapshot into `ledger`.
    pub async fn binance_reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &BinanceReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        if scope.venue != Venue::Binance {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_binance()?
            .reconcile_order(scope, target, ledger, clock, deadline)
            .await
    }
}
