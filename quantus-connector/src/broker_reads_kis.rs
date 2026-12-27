//! KIS read-only and daily-order reconciliation routing methods on [`Broker`].
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::kis::{
        daily_orders::{KisDailyOrderQuery, KisDailyOrderReconcileReport},
        kr_holdings::KisKrHoldingsSnapshot,
        quote::KisKrQuoteSnapshot,
        us_balance::{KisUsCashSnapshot, KisUsHoldingsSnapshot},
        us_ledger::{KisUsLedgerWindow, KisUsOpenOrdersSnapshot, KisUsOrderLookup, KisUsOrderRow},
    },
    core::{ConnectorError, Instrument, Scope},
    Broker,
};

impl<M> Broker<M> {
    /// Queries KIS domestic KR current price together with fail-closed halt judgement.
    pub async fn kis_kr_quote_with_halt<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        halt_notice: Option<bool>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KisKrQuoteSnapshot>, ConnectorError> {
        self.require_kis()?
            .kr_quote_with_halt(scope, instrument, halt_notice, clock, deadline)
            .await
    }

    /// read-only GET reconciliation of KIS domestic daily orders (`VTTC8001R`, all pages).
    pub async fn kis_daily_orders_reconcile<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        query: &KisDailyOrderQuery,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KisDailyOrderReconcileReport>, ConnectorError> {
        self.require_kis()?
            .daily_orders_reconcile(scope, query, clock, deadline)
            .await
    }

    /// Queries KIS US mock open original orders from the `VTTS3035R` order ledger.
    pub async fn kis_us_mock_open_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        window: Option<&KisUsLedgerWindow>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KisUsOpenOrdersSnapshot>, ConnectorError> {
        self.require_kis()?
            .us_mock_open_orders(scope, symbol, window, clock, deadline)
            .await
    }

    /// Looks up a single KIS US mock order status from the `VTTS3035R` order ledger.
    pub async fn kis_us_mock_order_status<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        lookup: &KisUsOrderLookup,
        window: Option<&KisUsLedgerWindow>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KisUsOrderRow>, ConnectorError> {
        self.require_kis()?
            .us_mock_order_status(scope, lookup, window, clock, deadline)
            .await
    }

    /// Queries exact USD available cash from KIS US mock `VTRP6504R` `output2`.
    pub async fn kis_us_mock_cash<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KisUsCashSnapshot>, ConnectorError> {
        self.require_kis()?
            .us_mock_cash(scope, clock, deadline)
            .await
    }

    /// Queries single-page KR mock holdings from KIS `VTTC8434R` `output1`; more pages
    /// than one is `Observed::Unknown`, never a partial list.
    pub async fn kis_kr_mock_holdings<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KisKrHoldingsSnapshot>, ConnectorError> {
        self.require_kis()?
            .kr_mock_holdings(scope, clock, deadline)
            .await
    }

    /// Queries deduplicated multi-page US mock holdings from KIS `VTRP6504R` `output1`.
    pub async fn kis_us_mock_holdings<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KisUsHoldingsSnapshot>, ConnectorError> {
        self.require_kis()?
            .us_mock_holdings(scope, clock, deadline)
            .await
    }
}
