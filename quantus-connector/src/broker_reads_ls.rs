//! LS Securities (`ls`) KR/US read-only routing methods on [`Broker`].
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::ls::types::{
        LsAccountVerification, LsOrdersQuery, LsOrdersSnapshot, LsPositionsSnapshot,
        LsQuoteSnapshot, LsRulesSnapshot,
    },
    core::{ConnectorError, Instrument, Scope},
    Broker,
};

impl<M> Broker<M> {
    /// Queries detailed LS KR (`t1101`) or US (`g3101`+`g3104`) quote with book/prev_close/halt.
    pub async fn ls_quote<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<LsQuoteSnapshot>, ConnectorError> {
        self.require_ls()?
            .quote_snapshot(scope, instrument, clock, deadline)
            .await
    }

    /// Queries LS KR (`t1102`) daily price limits or US (`g3101`+`g3104`) native trading-halt status.
    pub async fn ls_rules<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<LsRulesSnapshot>, ConnectorError> {
        self.require_ls()?
            .rules(scope, instrument, clock, deadline)
            .await
    }

    /// Queries paginated LS KR (`t0424`) or US (`COSOQ00201OutBlock4`) equity holdings.
    pub async fn ls_positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<LsPositionsSnapshot>, ConnectorError> {
        self.require_ls()?.positions(scope, clock, deadline).await
    }

    /// Queries paginated LS KR (`t0425`) or US (`COSAQ00102`, explicit `ord_dt` required) orders.
    pub async fn ls_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        query: &LsOrdersQuery,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<LsOrdersSnapshot>, ConnectorError> {
        self.require_ls()?
            .orders(scope, query, clock, deadline)
            .await
    }

    /// Verifies LS persisted token-to-account binding via KR `CSPAQ12200` or US `COSOQ02701`.
    pub async fn ls_verify_account<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<LsAccountVerification>, ConnectorError> {
        self.require_ls()?
            .verify_account(scope, clock, deadline)
            .await
    }
}
