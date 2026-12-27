//! Private GRVT adapter root (`Broker<ReadOnly>` read/reconcile surface + Builder Connect +
//! EIP-712 core + double-evidence `GrvtOrderClient`).
pub(crate) mod builder_auth;
pub(crate) mod builder_terminal;
pub(crate) mod builder_terminal_settlement;
pub(crate) mod connect;
pub(crate) mod connect_json;
pub(crate) mod connect_state;
pub(crate) mod connect_types;
pub(crate) mod connect_wire;
pub(crate) mod eip712_encode;
pub(crate) mod eip712_hash;
pub(crate) mod eip712_int;
pub(crate) mod env;
pub(crate) mod errors;
pub(crate) mod errors_reasons;
pub(crate) mod http;
pub(crate) mod http_json;
pub(crate) mod k256_signer;
pub(crate) mod order;
pub(crate) mod order_client;
pub(crate) mod order_dispatch;
pub(crate) mod order_fingerprint;
pub(crate) mod order_gate;
pub(crate) mod order_ledger;
pub(crate) mod order_plan;
pub(crate) mod order_reply;
pub(crate) mod order_verify;
pub(crate) mod order_wire;
pub(crate) mod read;
pub(crate) mod read_orders_parse;
pub(crate) mod read_parse;
pub(crate) mod read_types;
pub(crate) mod reconcile;
pub(crate) mod reconcile_eval;
pub(crate) mod signing;
pub(crate) mod signing_typed;

use std::fmt;

use qb_types::{
    time::{Clock, Deadline},
    Observed, Secret,
};

use crate::{
    adapters::grvt::{
        env::{grvt_is_valid_sub_account_id, GrvtEnv},
        http::{GrvtEndpointOverrides, GrvtHttpClient, GrvtHttpError},
        reconcile::{reconcile_grvt_order, GrvtReconcileTarget},
    },
    core::{ConnectorError, Scope},
    order::OrderLedgerPort,
    reconcile::ReconcileSnapshot,
};

/// Default maximum pagination depth for GRVT read-only `fill_history` reconciliation.
pub const DEFAULT_GRVT_MAX_PAGES: usize = 50;

/// Configuration for the read-only GRVT adapter attached to [`crate::Broker`].
pub struct GrvtConfig {
    pub env: GrvtEnv,
    pub api_key: Secret<String>,
    pub sub_account_id: String,
    pub endpoint_overrides: Option<GrvtEndpointOverrides>,
    pub max_pages: usize,
}

impl fmt::Debug for GrvtConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GrvtConfig")
            .field("env", &self.env)
            .field("api_key", &"[REDACTED]")
            .field("sub_account_id", &self.sub_account_id)
            .field("has_overrides", &self.endpoint_overrides.is_some())
            .field("max_pages", &self.max_pages)
            .finish()
    }
}

impl GrvtConfig {
    pub fn new(env: GrvtEnv, api_key: Secret<String>, sub_account_id: impl Into<String>) -> Self {
        Self {
            env,
            api_key,
            sub_account_id: sub_account_id.into(),
            endpoint_overrides: None,
            max_pages: DEFAULT_GRVT_MAX_PAGES,
        }
    }

    pub fn with_endpoint_overrides(mut self, overrides: GrvtEndpointOverrides) -> Self {
        self.endpoint_overrides = Some(overrides);
        self
    }

    pub fn with_max_pages(mut self, max_pages: usize) -> Self {
        self.max_pages = max_pages;
        self
    }
}

/// Private GRVT read-only adapter owned exclusively by [`crate::Broker`].
pub(crate) struct GrvtAdapter {
    http: GrvtHttpClient,
    api_key: Secret<String>,
    sub_account_id: String,
    max_pages: usize,
}

impl GrvtAdapter {
    pub(crate) fn new(config: GrvtConfig) -> Result<Self, ConnectorError> {
        if config.env != GrvtEnv::Testnet {
            return Err(ConnectorError::invalid_config("grvt_live_mode_forbidden"));
        }
        if config.api_key.expose().trim().is_empty() {
            return Err(ConnectorError::invalid_config("grvt_empty_api_key"));
        }
        if !grvt_is_valid_sub_account_id(&config.sub_account_id) {
            return Err(ConnectorError::invalid_config(
                "grvt_invalid_sub_account_id",
            ));
        }
        if config.max_pages == 0 {
            return Err(ConnectorError::invalid_config("grvt_invalid_max_pages"));
        }
        let http = GrvtHttpClient::new(config.env, config.endpoint_overrides.as_ref())?;
        Ok(Self {
            http,
            api_key: config.api_key,
            sub_account_id: config.sub_account_id,
            max_pages: config.max_pages,
        })
    }

    pub(crate) fn http(&self) -> &GrvtHttpClient {
        &self.http
    }

    pub(crate) fn sub_account_id(&self) -> &str {
        &self.sub_account_id
    }

    pub(crate) fn max_pages(&self) -> usize {
        self.max_pages
    }

    pub(crate) async fn ensure_session(&self, deadline: Deadline) -> Result<(), GrvtHttpError> {
        self.http
            .ensure_api_key_session(&self.api_key, deadline)
            .await
    }

    pub(crate) async fn reconcile_order<L, C>(
        &self,
        scope: &Scope,
        target: &GrvtReconcileTarget,
        ledger: &L,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<ReconcileSnapshot>, ConnectorError>
    where
        L: OrderLedgerPort + ?Sized,
        C: Clock + ?Sized,
    {
        reconcile_grvt_order(self, scope, target, ledger, clock, deadline).await
    }
}

#[cfg(test)]
mod edge_tests;
#[cfg(test)]
mod eip712_hash_tests;
#[cfg(test)]
mod env_guard_tests;
#[cfg(test)]
mod k256_signer_tests;
