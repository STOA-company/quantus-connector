//! Private Toss Securities adapter module (KR/US pilot & fractional locks, reads, reconcile, writes).
pub(crate) mod env;
pub(crate) mod errors;
pub(crate) mod http;
pub(crate) mod json;
pub(crate) mod order;
pub(crate) mod order_client;
pub(crate) mod order_fingerprint;
pub(crate) mod order_gate;
pub(crate) mod order_ledger;
pub(crate) mod order_validate;
pub(crate) mod order_wire;
pub(crate) mod read;
pub(crate) mod read_orders_parse;
pub(crate) mod read_parse;
pub(crate) mod read_positions;
pub(crate) mod reconcile;
pub(crate) mod reconcile_eval;
pub(crate) mod session;
pub(crate) mod types;

#[cfg(test)]
mod env_guard_tests;

use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use rust_decimal::Decimal;

use crate::{
    adapters::toss::{
        env::{reject_toss_prod_env, TossEnv},
        http::{TossCredentials, TossTransport},
        read::{
            fetch_toss_balances, fetch_toss_funding_snapshot, fetch_toss_open_orders,
            fetch_toss_positions, fetch_toss_quote, fetch_toss_sellable_quantity,
        },
        reconcile::reconcile_toss_order,
        types::{
            TossFundingSnapshot, TossOrderSnapshot, TossPositionSnapshot, TossReconcileTarget,
        },
    },
    core::{BalanceSnapshot, ConnectorError, Instrument, Quote, Scope},
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
};

/// Configuration for the Toss Securities adapter and guarded order client.
///
/// Default safety locks:
/// - `allow_us_pilot = false` (US reads/writes refused before HTTP/claim unless explicitly opted in)
/// - `allow_us_fractional = false` (US fractional orders refused before HTTP/claim unless opted in)
/// - `dry_run = true` (writes refused before HTTP/claim unless explicitly cleared)
#[derive(Debug)]
pub struct TossConfig {
    pub env: TossEnv,
    pub base_url: String,
    pub credentials: TossCredentials,
    pub account_seq: u64,
    pub allow_us_pilot: bool,
    pub allow_us_fractional: bool,
    pub dry_run: bool,
    pub allow_approved_external_read_hosts: bool,
}

impl TossConfig {
    pub fn new(
        env: TossEnv,
        base_url: impl Into<String>,
        credentials: TossCredentials,
        account_seq: u64,
    ) -> Self {
        Self {
            env,
            base_url: base_url.into(),
            credentials,
            account_seq,
            allow_us_pilot: false,
            allow_us_fractional: false,
            dry_run: true,
            allow_approved_external_read_hosts: false,
        }
    }

    pub fn with_allow_us_pilot(mut self, allow: bool) -> Self {
        self.allow_us_pilot = allow;
        self
    }

    pub fn with_allow_us_fractional(mut self, allow: bool) -> Self {
        self.allow_us_fractional = allow;
        self
    }

    pub fn with_dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    /// Opts a read-only (`Broker<ReadOnly>`) adapter under `TossEnv::Mock` into the pinned Toss HTTPS host.
    ///
    /// Ignored by [`crate::TossOrderClient`] and never overrides `TossEnv::Prod` hard-blocking.
    pub fn with_approved_external_read_hosts(mut self, allow: bool) -> Self {
        self.allow_approved_external_read_hosts = allow;
        self
    }
}

pub(crate) struct TossAdapter {
    transport: TossTransport,
}

impl TossAdapter {
    pub(crate) fn new(config: TossConfig) -> Result<Self, ConnectorError> {
        // Layer 3: block TossEnv::Prod at TossAdapter::new before constructing transport.
        reject_toss_prod_env(config.env)?;
        Ok(Self {
            transport: TossTransport::new_for_read_only(config)?,
        })
    }

    pub(crate) async fn quote<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        instrument: &Instrument,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Quote>, ConnectorError> {
        fetch_toss_quote(&self.transport, scope, instrument, clock, deadline).await
    }

    pub(crate) async fn balances<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<BalanceSnapshot>, ConnectorError> {
        fetch_toss_balances(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn funding_snapshot<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<TossFundingSnapshot>, ConnectorError> {
        fetch_toss_funding_snapshot(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn positions<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<TossPositionSnapshot>>, ConnectorError> {
        fetch_toss_positions(&self.transport, scope, clock, deadline).await
    }

    pub(crate) async fn sellable_quantity<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Decimal>, ConnectorError> {
        fetch_toss_sellable_quantity(&self.transport, scope, symbol, clock, deadline).await
    }

    pub(crate) async fn open_orders<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        symbol: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<Vec<TossOrderSnapshot>>, ConnectorError> {
        fetch_toss_open_orders(&self.transport, scope, symbol, clock, deadline).await
    }

    pub(crate) async fn reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &TossReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        reconcile_toss_order(&self.transport, scope, target, ledger, clock, deadline).await
    }
}
