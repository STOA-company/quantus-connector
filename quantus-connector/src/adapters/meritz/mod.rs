//! Meritz Securities (`meritz`) OpenAPI KR/US read adapter and guarded order client.
pub(crate) mod auth;
pub(crate) mod env;
pub(crate) mod errors;
pub(crate) mod http;
pub(crate) mod http_rows;
pub(crate) mod json;
pub(crate) mod order;
pub(crate) mod order_cancel;
pub(crate) mod order_change;
pub(crate) mod order_change_target;
pub(crate) mod order_client;
pub(crate) mod order_dispatch;
pub(crate) mod order_fingerprint;
pub(crate) mod order_gate;
pub(crate) mod order_ledger;
pub(crate) mod order_wire;
pub(crate) mod overseas_market;
pub(crate) mod parse;
pub(crate) mod read;
pub(crate) mod read_account;
pub(crate) mod read_orders;
pub(crate) mod read_orders_children;
pub(crate) mod read_orders_eval;
pub(crate) mod read_origin;
pub(crate) mod read_positions;
pub(crate) mod reconcile;
pub(crate) mod reconcile_cancel;
#[cfg(test)]
mod reconcile_prod_guard_tests;
pub(crate) mod reconcile_snapshot;
pub(crate) mod token;
pub(crate) mod types;
pub(crate) mod write_errors;

use qb_types::{
    time::{Clock, Deadline},
    Observed,
};

use crate::{
    adapters::meritz::{
        env::reject_virtual_account,
        http::MeritzTransport,
        read_origin::validate_meritz_read_origin,
        types::{
            MeritzConfig, MeritzOrderLookup, MeritzOrderRow, MeritzOrdersSnapshot,
            MeritzPositionsSnapshot, MeritzQuoteSnapshot,
        },
    },
    core::{BalanceSnapshot, ConnectorError, Instrument, Quote, Scope},
};

pub(crate) struct MeritzAdapter {
    transport: MeritzTransport,
}

impl MeritzAdapter {
    pub(crate) fn new(config: MeritzConfig, approved: bool) -> Result<Self, ConnectorError> {
        reject_virtual_account(config.virtual_account)?;
        validate_meritz_read_origin(config.env, &config.base_url, approved)?;
        Ok(Self {
            transport: MeritzTransport::new_read(config, approved)?,
        })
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
        read::fetch_quote(&self.transport, scope, instrument, clock, deadline).await
    }

    pub(crate) async fn quote_snapshot<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<MeritzQuoteSnapshot>, ConnectorError> {
        read::fetch_quote_snapshot(&self.transport, scope, instrument, clock, deadline).await
    }

    pub(crate) async fn balances<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
        read_account::fetch_balances(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<MeritzPositionsSnapshot>, ConnectorError> {
        read_positions::fetch_positions(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<MeritzOrdersSnapshot>, ConnectorError> {
        read_positions::fetch_orders(&self.transport, scope, symbol, clock, deadline).await
    }

    pub(crate) async fn order_status<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        lookup: &MeritzOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<MeritzOrderRow>, ConnectorError> {
        read_orders::fetch_order_status(&self.transport, scope, lookup, clock, deadline).await
    }
}
