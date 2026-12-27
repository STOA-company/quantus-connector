//! Read-only Hyperliquid `/info` and order reconciliation methods on [`crate::Broker`].
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::hyperliquid::{
        account::HlPerpCatalog,
        account_binding::HlAccountBinding,
        env::HlBuilderApprovalEvidence,
        order::HlReconcileTarget,
        order_evidence::{HlExposureEvidence, HlMarginModeEvidence},
        read_types::{
            HlClearinghouseState, HlL2Book, HlOpenOrder, HlOrderStatusSnapshot, HlUniverseSnapshot,
            HlUserFill,
        },
        reconcile::hl_reconcile_order,
    },
    broker::Broker,
    core::{ConnectorError, Scope, Venue},
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
};

impl Broker {
    /// Queries Hyperliquid `metaAndAssetCtxs` (`/info`).
    pub async fn hl_meta_and_asset_ctxs<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlUniverseSnapshot>, ConnectorError> {
        if scope.venue != Venue::Hyperliquid {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_hyperliquid()?
            .meta_and_asset_ctxs(scope, clock, deadline)
            .await
    }

    /// Queries Hyperliquid `clearinghouseState` (`/info`).
    pub async fn hl_clearinghouse_state<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        user_override: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlClearinghouseState>, ConnectorError> {
        if scope.venue != Venue::Hyperliquid {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_hyperliquid()?
            .clearinghouse_state(scope, user_override, clock, deadline)
            .await
    }

    /// Queries Hyperliquid `openOrders` (`/info`).
    pub async fn hl_open_orders(
        &self,
        scope: &Scope,
        user_override: Option<&str>,
        deadline: Deadline,
    ) -> Result<Observed<Vec<HlOpenOrder>>, ConnectorError> {
        if scope.venue != Venue::Hyperliquid {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_hyperliquid()?
            .open_orders(scope, user_override, deadline)
            .await
    }

    /// Queries Hyperliquid `l2Book` (`/info`).
    pub async fn hl_l2_book<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        coin: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlL2Book>, ConnectorError> {
        if scope.venue != Venue::Hyperliquid {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_hyperliquid()?
            .l2_book(scope, coin, clock, deadline)
            .await
    }

    /// Queries Hyperliquid `userFills` (`/info`).
    pub async fn hl_user_fills(
        &self,
        scope: &Scope,
        user_override: Option<&str>,
        deadline: Deadline,
    ) -> Result<Observed<Vec<HlUserFill>>, ConnectorError> {
        if scope.venue != Venue::Hyperliquid {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_hyperliquid()?
            .user_fills(scope, user_override, deadline)
            .await
    }

    /// Queries Hyperliquid `userFillsByTime` (`/info`).
    pub async fn hl_user_fills_by_time(
        &self,
        scope: &Scope,
        user_override: Option<&str>,
        start_time_ms: u64,
        end_time_ms: Option<u64>,
        deadline: Deadline,
    ) -> Result<Observed<Vec<HlUserFill>>, ConnectorError> {
        if scope.venue != Venue::Hyperliquid {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_hyperliquid()?
            .user_fills_by_time(scope, user_override, start_time_ms, end_time_ms, deadline)
            .await
    }

    /// Queries Hyperliquid `orderStatus` by numeric `oid` (`/info`).
    pub async fn hl_order_status_by_oid<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        user_override: Option<&str>,
        oid: u64,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlOrderStatusSnapshot>, ConnectorError> {
        if scope.venue != Venue::Hyperliquid {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_hyperliquid()?
            .order_status_by_oid(scope, user_override, oid, clock, deadline)
            .await
    }

    /// Queries Hyperliquid `orderStatus` by 128-bit `cloid` (`/info`).
    pub async fn hl_order_status_by_cloid<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        user_override: Option<&str>,
        cloid: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlOrderStatusSnapshot>, ConnectorError> {
        if scope.venue != Venue::Hyperliquid {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_hyperliquid()?
            .order_status_by_cloid(scope, user_override, cloid, clock, deadline)
            .await
    }

    /// Queries Hyperliquid `maxBuilderFee` (`/info`).
    pub async fn hl_max_builder_fee(
        &self,
        scope: &Scope,
        user_override: Option<&str>,
        builder_address: &str,
        deadline: Deadline,
    ) -> Result<Observed<u32>, ConnectorError> {
        if scope.venue != Venue::Hyperliquid {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_hyperliquid()?
            .max_builder_fee(scope, user_override, builder_address, deadline)
            .await
    }

    /// Reconciles one Hyperliquid order via `orderStatus` + `userFillsByTime` with exact Decimal
    /// conservation and verified account/cloid binding.
    pub async fn hl_reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &HlReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        if scope.venue != Venue::Hyperliquid {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        let adapter = self.require_hyperliquid()?;
        hl_reconcile_order(adapter, scope, target, ledger, clock, deadline).await
    }

    /// Reads the portfolio exposure snapshot an order for `coin` must carry, bound to the account's
    /// trading wallet.
    pub async fn hl_fetch_exposure_evidence<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        account: &HlAccountBinding,
        coin: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlExposureEvidence>, ConnectorError> {
        self.require_hyperliquid()?
            .fetch_exposure_evidence(scope, account, coin, clock, deadline)
            .await
    }

    /// Reads the trading wallet's margin mode for `coin`, also when it holds no position.
    pub async fn hl_fetch_margin_mode_evidence<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        account: &HlAccountBinding,
        coin: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlMarginModeEvidence>, ConnectorError> {
        self.require_hyperliquid()?
            .fetch_margin_mode_evidence(scope, account, coin, clock, deadline)
            .await
    }

    /// Fetches a sealed, origin- and environment-bound [`HlPerpCatalog`] from `/info metaAndAssetCtxs`.
    pub async fn hl_fetch_perp_catalog<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlPerpCatalog>, ConnectorError> {
        let adapter = self.require_hyperliquid()?;
        adapter.fetch_perp_catalog(scope, clock, deadline).await
    }

    /// Queries `/info maxBuilderFee` and returns env-, user-, builder-, and observation-time-bound
    /// [`HlBuilderApprovalEvidence`] for live builder fee validation.
    pub async fn hl_fetch_max_builder_fee_evidence<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        user_override: Option<&str>,
        builder_address: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlBuilderApprovalEvidence>, ConnectorError> {
        let adapter = self.require_hyperliquid()?;
        adapter
            .fetch_max_builder_fee_evidence(scope, user_override, builder_address, clock, deadline)
            .await
    }
}
