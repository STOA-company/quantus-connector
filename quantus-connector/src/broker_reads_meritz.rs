//! Meritz Securities (`meritz`) KR/US read-only routing methods on [`Broker`] (0 write paths).
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::meritz::types::{
        MeritzOrderLookup, MeritzOrderRow, MeritzOrdersSnapshot, MeritzPositionsSnapshot,
        MeritzQuoteSnapshot,
    },
    core::{ConnectorError, Instrument, Scope},
    Broker,
};

impl<M> Broker<M> {
    /// Queries Meritz KR (`/market/v1/{prices,orderbook}`) or US
    /// (`/market/v1/overseas/{prices,orderbook}`) quote with top-of-book spread.
    pub async fn meritz_quote<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<MeritzQuoteSnapshot>, ConnectorError> {
        self.require_meritz()?
            .quote_snapshot(scope, instrument, clock, deadline)
            .await
    }

    /// Queries paginated Meritz KR (`/accounts/v1/me/holdings`) or US
    /// (`/accounts/v1/me/overseas/holdings`) equity holdings.
    pub async fn meritz_positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<MeritzPositionsSnapshot>, ConnectorError> {
        self.require_meritz()?
            .positions(scope, clock, deadline)
            .await
    }

    /// Queries paginated Meritz KR (`/trading/v1/orders/history`) or US
    /// (`/trading/v1/overseas/orders/history`) order history.
    pub async fn meritz_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<MeritzOrdersSnapshot>, ConnectorError> {
        self.require_meritz()?
            .orders(scope, symbol, clock, deadline)
            .await
    }

    /// Queries a single Meritz KR or US order status across all history pages.
    pub async fn meritz_order_status<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        lookup: &MeritzOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<MeritzOrderRow>, ConnectorError> {
        self.require_meritz()?
            .order_status(scope, lookup, clock, deadline)
            .await
    }
}
