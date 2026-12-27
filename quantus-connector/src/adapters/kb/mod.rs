//! Private KB Securities (`B2C REST`) KR/US read-only adapter facade and internal submodules.
pub(crate) mod env;
pub(crate) mod env_parse;
pub(crate) mod errors;
pub(crate) mod http;
pub(crate) mod http_check;
pub(crate) mod json;
pub(crate) mod kr_holdings;
pub(crate) mod order;
pub(crate) mod order_cancel;
pub(crate) mod order_client;
pub(crate) mod order_fingerprint;
pub(crate) mod order_gate;
pub(crate) mod order_ledger;
pub(crate) mod order_outcome;
pub(crate) mod order_wire;
pub(crate) mod parse;
pub(crate) mod read;
pub(crate) mod read_extra;
pub(crate) mod read_orders;
pub(crate) mod read_orders_cancel;
pub(crate) mod read_positions;
pub(crate) mod reconcile;
pub(crate) mod reconcile_cancel;
pub(crate) mod reconcile_cancel_eval;
pub(crate) mod reconcile_routes;
pub(crate) mod types;
pub(crate) mod wire_limits;

use qb_types::{
    time::{Clock, Deadline},
    Money, Observed,
};
use rust_decimal::Decimal;

use crate::{
    adapters::kb::{
        env::validate_kb_read_origin,
        http::KbTransport,
        read::{fetch_kb_balances, fetch_kb_quote},
        read_extra::fetch_kb_orderable_cash,
        read_orders::fetch_kb_orders,
        read_positions::{fetch_kb_positions, fetch_kb_sellable_quantity},
        types::{KbConfig, KbOrdersSnapshot, KbPositionsSnapshot},
    },
    core::{BalanceSnapshot, ConnectorError, Instrument, Quote, Scope},
};

/// Read-only KB Securities (`B2C REST`) adapter owned internally by [`crate::Broker`].
pub(crate) struct KbAdapter {
    transport: KbTransport,
}

impl KbAdapter {
    pub(crate) fn new(config: KbConfig, approved: bool) -> Result<Self, ConnectorError> {
        // Layer 2: re-enforce Prod/non-loopback blocking at adapter construction boundary
        // (only the exact official read host passes, and only with the approval flag).
        validate_kb_read_origin(config.env, &config.base_url, approved)?;
        let transport = KbTransport::new_read(config, approved)?;
        Ok(Self { transport })
    }

    pub(crate) fn http_attempts(&self) -> usize {
        self.transport.http_attempts()
    }

    pub(crate) async fn quote<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Quote>, ConnectorError> {
        fetch_kb_quote(&self.transport, scope, instrument, clock, deadline).await
    }

    pub(crate) async fn balances<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
        fetch_kb_balances(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KbPositionsSnapshot>, ConnectorError> {
        fetch_kb_positions(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn sellable_quantity<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Decimal>, ConnectorError> {
        fetch_kb_sellable_quantity(&self.transport, scope, symbol, clock, deadline).await
    }

    pub(crate) async fn orderable_cash(
        &self,
        scope: &Scope,
        symbol: &str,
        deadline: Deadline,
    ) -> Result<Observed<Money>, ConnectorError> {
        fetch_kb_orderable_cash(&self.transport, scope, symbol, deadline).await
    }

    pub(crate) async fn orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<KbOrdersSnapshot>, ConnectorError> {
        fetch_kb_orders(&self.transport, scope, symbol, clock, deadline).await
    }
}
