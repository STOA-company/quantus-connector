//! KB Securities (`B2C REST`) KR/US read-only routing methods on [`Broker`].
use qb_types::{
    time::{Clock, Deadline},
    Money, Observed,
};
use rust_decimal::Decimal;

use crate::{
    adapters::kb::types::{KbOrdersSnapshot, KbPositionsSnapshot},
    core::{ConnectorError, Scope, Venue},
    Broker,
};

impl<M> Broker<M> {
    /// Queries KB KR (`SSQM2952`, enforcing 10-field quantity semantics guard) or US
    /// (`SPQM2226`, deduplicated by `KB_US_ROW_KEY` with disguised-empty detection) holdings.
    pub async fn kb_positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KbPositionsSnapshot>, ConnectorError> {
        if scope.venue != Venue::Kb {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_kb()?.positions(scope, clock, deadline).await
    }

    /// Queries KB per-symbol sellable quantity:
    /// - KR: `SSQM2952` when complete (with quantity guard) or paginated `SSQM1801` (`KB_KR_SELLABLE_ROW_KEY`).
    /// - US: verified `SPQM2226` holdings.
    pub async fn kb_sellable_quantity<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Decimal>, ConnectorError> {
        if scope.venue != Venue::Kb {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_kb()?
            .sellable_quantity(scope, symbol, clock, deadline)
            .await
    }

    /// Queries KB symbol-specific orderable cash (`ssqm1802` KR; `skqm2106` US requiring `is_integrated`).
    pub async fn kb_orderable_cash(
        &self,
        scope: &Scope,
        symbol: &str,
        deadline: Deadline,
    ) -> Result<Observed<Money>, ConnectorError> {
        if scope.venue != Venue::Kb {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_kb()?
            .orderable_cash(scope, symbol, deadline)
            .await
    }

    /// Queries paginated KB KR (`SSQM2341` + `SIQM4900`) or US (`SPQM2204`) day orders.
    pub async fn kb_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KbOrdersSnapshot>, ConnectorError> {
        if scope.venue != Venue::Kb {
            return Err(ConnectorError::unsupported("venue_mismatch"));
        }
        self.require_kb()?
            .orders(scope, symbol, clock, deadline)
            .await
    }
}
