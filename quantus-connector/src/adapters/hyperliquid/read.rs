//! Read-only Hyperliquid `/info` adapter implementing unified quotes, balances, books, and fills.
use qb_types::{
    time::{Clock, Deadline},
    Observed,
};
use serde_json::{json, Map, Value};

use crate::{
    adapters::hyperliquid::{
        account::HlPerpCatalog,
        env::{
            hl_normalize_address, hl_normalize_cloid, hl_normalize_coin, HlBuilderApprovalEvidence,
            HlConfig, HlEnv, HlFeatureGate,
        },
        errors::{HlError, HlErrorKind},
        http::HlHttpClient,
        read_parse::{
            hl_parse_clearinghouse_state, hl_parse_l2_book, hl_parse_max_builder_fee,
            hl_parse_meta_and_asset_ctxs, hl_parse_open_orders, hl_parse_order_status,
            hl_parse_user_fills,
        },
        read_types::{
            HlClearinghouseState, HlL2Book, HlOpenOrder, HlOrderLookup, HlOrderStatusSnapshot,
            HlUniverseSnapshot, HlUserFill,
        },
    },
    core::{ConnectorError, Market, Product, Scope, Venue},
};

/// Read-only Hyperliquid adapter wired into [`crate::Broker`].
#[derive(Debug)]
pub struct HlAdapter {
    pub(super) http: HlHttpClient,
    pub(super) feature_gate: HlFeatureGate,
    user_address: Option<String>,
}

impl HlAdapter {
    pub fn new(config: HlConfig) -> Result<Self, ConnectorError> {
        let user_address = config.normalized_user_address()?;
        let http = HlHttpClient::new(
            config.env,
            config.base_url_override.as_deref(),
            config.allow_approved_external_read_hosts,
        )?;
        Ok(Self {
            http,
            feature_gate: config.feature_gate,
            user_address,
        })
    }

    pub const fn env(&self) -> HlEnv {
        self.http.env()
    }

    /// The configured wallet reconciliation is bound to, if any.
    pub fn configured_user_address(&self) -> Option<&str> {
        self.user_address.as_deref()
    }

    /// Fetches `/info metaAndAssetCtxs` from this adapter's bound origin and constructs a sealed,
    /// immutable, origin-verified [`HlPerpCatalog`] for planning and for order and cancel authorization.
    pub async fn fetch_perp_catalog<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlPerpCatalog>, ConnectorError> {
        match self.meta_and_asset_ctxs(scope, clock, deadline).await? {
            Observed::Known(snapshot) => {
                match HlPerpCatalog::from_adapter_universe(self.http.origin(), &snapshot) {
                    Ok(catalog) => Ok(Observed::Known(catalog)),
                    Err(err) => Ok(Observed::Unknown {
                        reason: err.to_string(),
                    }),
                }
            }
            Observed::Unknown { reason } => Ok(Observed::Unknown { reason }),
        }
    }

    /// Queries `/info maxBuilderFee` and returns env-, user-, builder-, and observation-time-bound
    /// [`HlBuilderApprovalEvidence`] for live builder fee authorization.
    pub async fn fetch_max_builder_fee_evidence<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        user_override: Option<&str>,
        builder_address: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlBuilderApprovalEvidence>, ConnectorError> {
        let user = self.resolve_user_address(user_override)?;
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        match self
            .max_builder_fee(scope, Some(&user), builder_address, deadline)
            .await?
        {
            Observed::Known(max_fee) => {
                match HlBuilderApprovalEvidence::new(
                    self.env(),
                    &user,
                    builder_address,
                    max_fee,
                    observed_at,
                ) {
                    Ok(ev) => Ok(Observed::Known(ev)),
                    Err(err) => Ok(Observed::Unknown {
                        reason: err.to_string(),
                    }),
                }
            }
            Observed::Unknown { reason } => Ok(Observed::Unknown { reason }),
        }
    }

    /// Queries `POST /info {"type": "metaAndAssetCtxs"}`.
    pub async fn meta_and_asset_ctxs<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlUniverseSnapshot>, ConnectorError> {
        validate_hl_read_scope(scope, self.env(), self.feature_gate)?;
        let raw = match self
            .http
            .post_info(&json!({ "type": "metaAndAssetCtxs" }), deadline)
            .await
        {
            Ok(v) => v,
            Err(err) => {
                return Ok(Observed::Unknown {
                    reason: err.to_string(),
                })
            }
        };
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        match hl_parse_meta_and_asset_ctxs(self.env(), &raw, observed_at) {
            Ok(snap) => Ok(Observed::Known(snap)),
            Err(err) => Ok(Observed::Unknown {
                reason: err.to_string(),
            }),
        }
    }

    /// Queries `POST /info {"type": "clearinghouseState", "user": ...}`.
    pub async fn clearinghouse_state<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        user_override: Option<&str>,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlClearinghouseState>, ConnectorError> {
        validate_hl_read_scope(scope, self.env(), self.feature_gate)?;
        let user = self.resolve_user_address(user_override)?;
        let raw = match self
            .http
            .post_info(
                &json!({ "type": "clearinghouseState", "user": user }),
                deadline,
            )
            .await
        {
            Ok(v) => v,
            Err(err) => {
                return Ok(Observed::Unknown {
                    reason: err.to_string(),
                })
            }
        };
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        match hl_parse_clearinghouse_state(&user, &raw, observed_at) {
            Ok(state) => Ok(Observed::Known(state)),
            Err(err) => Ok(Observed::Unknown {
                reason: err.to_string(),
            }),
        }
    }

    /// Queries `POST /info {"type": "openOrders", "user": ...}`.
    pub async fn open_orders(
        &self,
        scope: &Scope,
        user_override: Option<&str>,
        deadline: Deadline,
    ) -> Result<Observed<Vec<HlOpenOrder>>, ConnectorError> {
        validate_hl_read_scope(scope, self.env(), self.feature_gate)?;
        let user = self.resolve_user_address(user_override)?;
        let raw = match self
            .http
            .post_info(&json!({ "type": "openOrders", "user": user }), deadline)
            .await
        {
            Ok(v) => v,
            Err(err) => {
                return Ok(Observed::Unknown {
                    reason: err.to_string(),
                })
            }
        };
        match hl_parse_open_orders(&raw) {
            Ok(rows) => Ok(Observed::Known(rows)),
            Err(err) => Ok(Observed::Unknown {
                reason: err.to_string(),
            }),
        }
    }

    /// Queries `POST /info {"type": "l2Book", "coin": ...}` and verifies returned coin equality.
    pub async fn l2_book<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        coin: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlL2Book>, ConnectorError> {
        validate_hl_read_scope(scope, self.env(), self.feature_gate)?;
        let norm_coin = hl_normalize_coin(coin).map_err(HlError::into_connector_error)?;
        let raw = match self
            .http
            .post_info(&json!({ "type": "l2Book", "coin": norm_coin }), deadline)
            .await
        {
            Ok(v) => v,
            Err(err) => {
                return Ok(Observed::Unknown {
                    reason: err.to_string(),
                })
            }
        };
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        match hl_parse_l2_book(&raw, observed_at) {
            Ok(book) if book.coin == norm_coin => Ok(Observed::Known(book)),
            Ok(_) => Ok(Observed::Unknown {
                reason: "hl_l2_coin_mismatch".to_owned(),
            }),
            Err(err) => Ok(Observed::Unknown {
                reason: err.to_string(),
            }),
        }
    }

    /// Queries `POST /info {"type": "userFills", "user": ...}`.
    pub async fn user_fills(
        &self,
        scope: &Scope,
        user_override: Option<&str>,
        deadline: Deadline,
    ) -> Result<Observed<Vec<HlUserFill>>, ConnectorError> {
        validate_hl_read_scope(scope, self.env(), self.feature_gate)?;
        let user = self.resolve_user_address(user_override)?;
        let raw = match self
            .http
            .post_info(&json!({ "type": "userFills", "user": user }), deadline)
            .await
        {
            Ok(v) => v,
            Err(err) => {
                return Ok(Observed::Unknown {
                    reason: err.to_string(),
                })
            }
        };
        match hl_parse_user_fills(&raw) {
            Ok(rows) => Ok(Observed::Known(rows)),
            Err(err) => Ok(Observed::Unknown {
                reason: err.to_string(),
            }),
        }
    }

    /// Queries `POST /info {"type": "userFillsByTime", "user": ..., "startTime": ..., "endTime": ...}`.
    pub async fn user_fills_by_time(
        &self,
        scope: &Scope,
        user_override: Option<&str>,
        start_time_ms: u64,
        end_time_ms: Option<u64>,
        deadline: Deadline,
    ) -> Result<Observed<Vec<HlUserFill>>, ConnectorError> {
        validate_hl_read_scope(scope, self.env(), self.feature_gate)?;
        let user = self.resolve_user_address(user_override)?;
        let mut obj = Map::new();
        obj.insert(
            "type".to_owned(),
            Value::String("userFillsByTime".to_owned()),
        );
        obj.insert("user".to_owned(), Value::String(user));
        obj.insert("startTime".to_owned(), Value::from(start_time_ms));
        if let Some(end_ms) = end_time_ms {
            obj.insert("endTime".to_owned(), Value::from(end_ms));
        }
        let raw = match self.http.post_info(&Value::Object(obj), deadline).await {
            Ok(v) => v,
            Err(err) => {
                return Ok(Observed::Unknown {
                    reason: err.to_string(),
                })
            }
        };
        match hl_parse_user_fills(&raw) {
            Ok(rows) => Ok(Observed::Known(rows)),
            Err(err) => Ok(Observed::Unknown {
                reason: err.to_string(),
            }),
        }
    }

    /// Queries `POST /info {"type": "orderStatus", "user": ..., "oid": u64}`.
    pub async fn order_status_by_oid<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        user_override: Option<&str>,
        oid: u64,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlOrderStatusSnapshot>, ConnectorError> {
        validate_hl_read_scope(scope, self.env(), self.feature_gate)?;
        let user = self.resolve_user_address(user_override)?;
        let body = json!({ "type": "orderStatus", "user": user, "oid": oid });
        self.fetch_order_status(&body, &HlOrderLookup::Oid(oid), clock, deadline)
            .await
    }

    /// Queries `POST /info {"type": "orderStatus", "user": ..., "oid": "0x..."}` by 128-bit `cloid`.
    pub async fn order_status_by_cloid<C: Clock + ?Sized>(
        &self,
        scope: &Scope,
        user_override: Option<&str>,
        cloid: &str,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlOrderStatusSnapshot>, ConnectorError> {
        validate_hl_read_scope(scope, self.env(), self.feature_gate)?;
        let user = self.resolve_user_address(user_override)?;
        let norm_cloid = hl_normalize_cloid(cloid).map_err(HlError::into_connector_error)?;
        let body = json!({ "type": "orderStatus", "user": user, "oid": norm_cloid });
        self.fetch_order_status(&body, &HlOrderLookup::Cloid(norm_cloid), clock, deadline)
            .await
    }

    /// Queries `POST /info {"type": "maxBuilderFee", "user": ..., "builder": ...}`.
    pub async fn max_builder_fee(
        &self,
        scope: &Scope,
        user_override: Option<&str>,
        builder_address: &str,
        deadline: Deadline,
    ) -> Result<Observed<u32>, ConnectorError> {
        validate_hl_read_scope(scope, self.env(), self.feature_gate)?;
        let user = self.resolve_user_address(user_override)?;
        let builder =
            hl_normalize_address(builder_address).map_err(HlError::into_connector_error)?;
        let raw = match self
            .http
            .post_info(
                &json!({ "type": "maxBuilderFee", "user": user, "builder": builder }),
                deadline,
            )
            .await
        {
            Ok(v) => v,
            Err(err) => {
                return Ok(Observed::Unknown {
                    reason: err.to_string(),
                })
            }
        };
        match hl_parse_max_builder_fee(&raw) {
            Ok(fee_tenths_bp) => Ok(Observed::Known(fee_tenths_bp)),
            Err(err) => Ok(Observed::Unknown {
                reason: err.to_string(),
            }),
        }
    }

    async fn fetch_order_status<C: Clock + ?Sized>(
        &self,
        body: &Value,
        requested: &HlOrderLookup,
        clock: &C,
        deadline: Deadline,
    ) -> Result<Observed<HlOrderStatusSnapshot>, ConnectorError> {
        let raw = match self.http.post_info(body, deadline).await {
            Ok(v) => v,
            Err(err) => {
                return Ok(Observed::Unknown {
                    reason: err.to_string(),
                })
            }
        };
        let observed_at = clock.now().map_err(|_| ConnectorError::ClockFailure)?;
        match hl_parse_order_status(&raw, observed_at, requested) {
            Ok(snap) => Ok(Observed::Known(snap)),
            Err(err) => Ok(Observed::Unknown {
                reason: err.to_string(),
            }),
        }
    }

    fn resolve_user_address(&self, user_override: Option<&str>) -> Result<String, ConnectorError> {
        match user_override {
            Some(raw) => hl_normalize_address(raw).map_err(HlError::into_connector_error),
            None => self.user_address.clone().ok_or_else(|| {
                HlError::new(
                    HlErrorKind::InvalidAddress,
                    "hl_user_address_not_configured",
                )
                .into_connector_error()
            }),
        }
    }
}

pub(crate) fn validate_hl_read_scope(
    scope: &Scope,
    env: HlEnv,
    gate: HlFeatureGate,
) -> Result<(), ConnectorError> {
    if scope.venue != Venue::Hyperliquid {
        return Err(ConnectorError::unsupported("venue_mismatch"));
    }
    if scope.market != Market::Crypto || scope.product != Product::Linear {
        return Err(ConnectorError::unsupported("hl_requires_crypto_linear"));
    }
    gate.check_read_allowed(env, scope.mode)
        .map_err(HlError::into_connector_error)
}
