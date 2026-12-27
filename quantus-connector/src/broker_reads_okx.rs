//! OKX read-only and reconciliation routing methods on [`Broker`].
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::{
        okx::OkxAccountConfig,
        okx_reconcile::{OkxOrderLookup, OkxOrderStatusSnapshot, OkxReconcileTarget},
    },
    core::{BalanceSnapshot, ConnectorError, Scope, Venue},
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
    Broker,
};

impl<M> Broker<M> {
    /// Always re-measures OKX settled available balance (`availBal`, `SettlementVerified`) for one asset.
    pub async fn okx_available_balance<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        asset: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
        if scope.venue != Venue::Okx {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_okx()?
            .available_balance(scope, asset, clock, deadline)
            .await
    }

    /// Queries `GET /api/v5/account/config` and strictly maps `acctLv` to spot `tdMode` (`cash`/`cross`).
    pub async fn okx_account_config<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<OkxAccountConfig>, ConnectorError> {
        if scope.venue != Venue::Okx {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_okx()?
            .account_config(scope, clock, deadline)
            .await
    }

    /// Queries single OKX order status over `GET /api/v5/trade/order` (fail-closed on empty `data`).
    pub async fn okx_order_status<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        lookup: &OkxOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<OkxOrderStatusSnapshot>, ConnectorError> {
        if scope.venue != Venue::Okx {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_okx()?
            .order_status(scope, lookup, clock, deadline)
            .await
    }

    /// Queries all paginated OKX pending open orders over `GET /api/v5/trade/orders-pending`.
    pub async fn okx_open_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        inst_id: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<OkxOrderStatusSnapshot>>, ConnectorError> {
        if scope.venue != Venue::Okx {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_okx()?
            .open_orders(scope, inst_id, clock, deadline)
            .await
    }

    /// Reconciles one OKX order across `GET /api/v5/trade/order` + paginated `/api/v5/trade/fills`,
    /// verifies exact Decimal conservation, and persists the snapshot into `ledger`.
    pub async fn okx_reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &OkxReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        if scope.venue != Venue::Okx {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_okx()?
            .reconcile_order(scope, target, ledger, clock, deadline)
            .await
    }
}
